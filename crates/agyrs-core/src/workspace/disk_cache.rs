//! Private V2 catalog for workspace generations.

use super::FileChangeStamp;
use super::ast_cache::FileFingerprint;
use super::repo::{IndexedDecodeKind, MAX_INDEXED_FILE_BYTES, RepoHandle};
use crate::env_flags::read_optional_env_bool;
use crate::paths::{
    canonicalize_best_effort, is_safe_private_storage_dir, resolve_plugin_data_dir, short_path_hash,
};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::hash::BuildHasher;
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

const MAGIC: &[u8; 8] = b"AGYIC002";
const SHA256_LEN: usize = 32;
/// Maximum size of a single serialized repo cache file (64 MiB).
pub(super) const MAX_REPO_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// V2 has a single checksum, so even a filtered read must scan the entire snapshot.
const MAX_SCOPED_CACHE_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum total size of catalog and trace snapshots under `index-cache` (256 MiB).
const MAX_TOTAL_CACHE_BYTES: usize = 256 * 1024 * 1024;
// Allow a previous-version worker to finish publishing during an upgrade.
const LEGACY_CACHE_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const STALE_TEMP_AGE: Duration = Duration::from_secs(60);
const CACHE_LOCK_FILE: &str = ".publish.lock";
const FILE_SHARE_READ_WRITE: u32 = 1 | 2;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

static NEXT_SAVE_GEN: AtomicU64 = AtomicU64::new(1);
static LATEST_SAVE_GEN: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();

fn next_save_generation(key: PathBuf) -> u64 {
    let save_gen = NEXT_SAVE_GEN.fetch_add(1, Ordering::Relaxed);
    LATEST_SAVE_GEN
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .insert(key, save_gen);
    save_gen
}

fn is_latest_save_generation(canon_root: &Path, save_gen: u64) -> bool {
    LATEST_SAVE_GEN
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .get(canon_root)
        .is_some_and(|&latest| latest == save_gen)
}

pub(super) struct DiskCacheEntry {
    pub(super) fingerprint: FileFingerprint,
    pub(super) stamp: FileChangeStamp,
    pub(super) decode_kind: IndexedDecodeKind,
    pub(super) text: Option<Arc<str>>,
    // Kept as an optional derived field for the sync loader contract. V2 stores
    // only source text and reconstructs trigrams from that text.
    pub(super) derived: Option<Derived>,
}

/// Compatibility placeholder for the workspace sync loader. V2 snapshots do
/// not persist derived trigram or symbol sections, so normal loads leave this
/// field empty and rebuild trigrams from the cached source text.
pub(in crate::workspace) struct Derived;

impl Derived {
    pub(in crate::workspace) fn restore(
        self,
        _cache: &super::ast_cache::FileAstCache,
        _path: &Path,
        text: &Arc<str>,
        _fingerprint: FileFingerprint,
        _read: (u64, FileChangeStamp),
    ) -> Option<Vec<u32>> {
        super::trigram::extract_unique_trigrams(text.as_bytes())
    }
}

#[derive(Debug, Clone)]
pub(super) struct DiskCacheWriteEntry {
    pub(super) rel_posix: String,
    pub(super) fingerprint: FileFingerprint,
    pub(super) stamp: FileChangeStamp,
    pub(super) decode_kind: IndexedDecodeKind,
    pub(super) text: Option<Arc<str>>,
}

fn resolve_disk_cache_flag(raw: Result<Option<bool>, String>, enabled_by_default: bool) -> bool {
    match raw {
        Ok(Some(enabled)) => enabled,
        Ok(None) => enabled_by_default,
        Err(_) => false,
    }
}

fn is_disk_cache_enabled(enabled_by_default: bool) -> bool {
    let raw = read_optional_env_bool("AGYRS_INDEX_DISK_CACHE");
    if cfg!(test) {
        let has_explicit_plugin_data = std::env::var_os("AGYRS_PLUGIN_DATA")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        return matches!(raw, Ok(Some(true))) && has_explicit_plugin_data;
    }
    resolve_disk_cache_flag(raw, enabled_by_default)
}

pub(super) struct CacheDir {
    path: PathBuf,
}

impl From<PathBuf> for CacheDir {
    fn from(path: PathBuf) -> Self {
        Self { path }
    }
}

impl CacheDir {
    pub(super) fn load(&self, root: &Path) -> HashMap<String, DiskCacheEntry> {
        load_repo_cache_in(&self.path, root)
    }
}

impl RepoHandle {
    pub const MAX_TRACE_CACHE_BYTES: usize = 24 * 1024 * 1024;

    /// Trace queries share the full catalog's private storage policy.
    pub fn trace_cache_enabled(&self) -> bool {
        self.disk_cache_dir(None, true).is_some()
    }

    fn trace_cache_path(&self) -> Option<PathBuf> {
        let dir = self.disk_cache_dir(None, true)?;
        Some(
            dir.path
                .join(format!("{}.trace1.bin", short_path_hash(&self.root))),
        )
    }

    /// Scheduling hint only. Loading still validates the snapshot and its inputs.
    pub fn has_trace_cache(&self) -> bool {
        self.trace_cache_path().is_some_and(|path| path.is_file())
    }

    /// The analyzer validates parser compatibility and source identity.
    pub fn load_trace_cache(&self) -> Option<Vec<u8>> {
        let path = self.trace_cache_path()?;
        let mut bytes =
            read_bounded_cache(&path, (Self::MAX_TRACE_CACHE_BYTES + SHA256_LEN) as u64)?;
        let len = bytes.len().checked_sub(SHA256_LEN)?;
        if crate::rev::sha256_bytes(&bytes[..len]) != bytes[len..] {
            return None;
        }
        bytes.truncate(len);
        Some(bytes)
    }

    /// Publish atomically. Contention or unavailable storage skips this save.
    pub fn save_trace_cache(&self, payload: &[u8]) -> bool {
        if payload.len() > Self::MAX_TRACE_CACHE_BYTES {
            return false;
        }
        self.save_trace_cache_with(|| true, |out| out.write_all(payload))
    }

    /// Stream the trace payload into private staging. The producer must propagate
    /// serialization errors. The final cancellation check runs under the publish lock.
    pub fn save_trace_cache_with(
        &self,
        can_save: impl Fn() -> bool,
        write: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
    ) -> bool {
        let Some(path) = self.trace_cache_path() else {
            return false;
        };
        publish_trace_cache(&path, &can_save, write)
    }

    pub(super) fn disk_cache_dir(
        &self,
        explicit: Option<&Path>,
        enabled_by_default: bool,
    ) -> Option<CacheDir> {
        if let Some(dir) = explicit {
            return Some(dir.to_owned().into());
        }
        if !is_disk_cache_enabled(enabled_by_default) {
            return None;
        }
        let cache_dir = resolve_plugin_data_dir()?.join("index-cache");
        if !is_safe_private_storage_dir(&cache_dir, &self.root) {
            return None;
        }
        Some(cache_dir.into())
    }

    pub(super) fn scoped_cache<'a>(
        &self,
        explicit: Option<&Path>,
        candidates: impl Iterator<Item = (&'a str, u64)> + Clone,
        used_bytes: usize,
    ) -> HashMap<String, DiskCacheEntry> {
        if !FileChangeStamp::has_probe()
            || used_bytes >= self.max_content_bytes
            || candidates.clone().next().is_none()
        {
            return HashMap::new();
        }
        // V2 must hash the entire snapshot. Opt in for scoped reads: fewer I/O
        // requests can still cost more than parallel reads on a warm filesystem.
        let Some(dir) = self.disk_cache_dir(explicit, false) else {
            return HashMap::new();
        };
        load_scoped_repo_cache_in(
            &dir.path,
            &self.root,
            candidates,
            self.max_content_bytes - used_bytes,
        )
    }
}

fn cache_file_path(cache_dir: &Path, workspace_root: &Path) -> PathBuf {
    cache_dir.join(format!("{}.v2.bin", short_path_hash(workspace_root)))
}

fn encode_decode_kind(kind: IndexedDecodeKind) -> Option<u8> {
    match kind {
        IndexedDecodeKind::Unloaded => None,
        IndexedDecodeKind::Utf8 => Some(1),
        IndexedDecodeKind::Utf16Bom => Some(2),
        IndexedDecodeKind::Utf16Bomless => Some(3),
        IndexedDecodeKind::NonUtf8Auto => Some(4),
        IndexedDecodeKind::Binary => Some(5),
        IndexedDecodeKind::TooLarge => Some(6),
        IndexedDecodeKind::Unreadable => None,
    }
}

fn decode_kind_from_byte(b: u8) -> Option<IndexedDecodeKind> {
    match b {
        1 => Some(IndexedDecodeKind::Utf8),
        2 => Some(IndexedDecodeKind::Utf16Bom),
        3 => Some(IndexedDecodeKind::Utf16Bomless),
        4 => Some(IndexedDecodeKind::NonUtf8Auto),
        5 => Some(IndexedDecodeKind::Binary),
        6 => Some(IndexedDecodeKind::TooLarge),
        _ => None,
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        if end > self.bytes.len() {
            return None;
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Some(slice)
    }

    fn take_u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn take_u32(&mut self) -> Option<u32> {
        let b: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(u32::from_le_bytes(b))
    }

    fn take_u64(&mut self) -> Option<u64> {
        let b: [u8; 8] = self.take(8)?.try_into().ok()?;
        Some(u64::from_le_bytes(b))
    }

    fn take_i128(&mut self) -> Option<i128> {
        let b: [u8; 16] = self.take(16)?.try_into().ok()?;
        Some(i128::from_le_bytes(b))
    }

    fn take_str(&mut self, len: usize) -> Option<&'a str> {
        let slice = self.take(len)?;
        std::str::from_utf8(slice).ok()
    }
}

fn sha256_bytes(data: &[u8]) -> Option<[u8; SHA256_LEN]> {
    Some(crate::rev::sha256_bytes(data))
}

fn deserialize_repo_cache(
    raw: &[u8],
    wanted: Option<&HashSet<&str>>,
) -> Option<HashMap<String, DiskCacheEntry>> {
    if raw.len() < MAGIC.len() + 4 + SHA256_LEN || raw.len() > MAX_REPO_CACHE_BYTES {
        return None;
    }
    let payload_len = raw.len() - SHA256_LEN;
    let payload = &raw[..payload_len];
    let expected_sig = &raw[payload_len..];
    let actual_sig = sha256_bytes(payload)?;
    if expected_sig != actual_sig {
        return None;
    }

    let mut cur = Cursor {
        bytes: payload,
        pos: 0,
    };
    if cur.take(MAGIC.len())? != MAGIC {
        return None;
    }
    let count = cur.take_u32()? as usize;
    let capacity = wanted.map_or(count, |paths| paths.len().min(count));
    let mut map = HashMap::with_capacity(capacity.min(65_536));
    for _ in 0..count {
        let rel_len = cur.take_u32()? as usize;
        let rel = cur.take_str(rel_len)?;
        let len = cur.take_u64()?;
        let mtime_ns = cur.take_i128()?;
        let stamp = FileChangeStamp([cur.take_u64()?, cur.take_u64()?, cur.take_u64()?]);
        let decode_kind = decode_kind_from_byte(cur.take_u8()?)?;
        let has_text = cur.take_u8()?;
        let text = match has_text {
            0 => None,
            1 => {
                let text_len = cur.take_u32()? as usize;
                Some(cur.take_str(text_len)?)
            }
            _ => return None,
        };
        // Validate every record, but only own paths and texts needed by this load.
        if wanted.is_some_and(|paths| !paths.contains(rel)) {
            continue;
        }
        map.insert(
            rel.to_owned(),
            DiskCacheEntry {
                fingerprint: FileFingerprint { len, mtime_ns },
                stamp,
                decode_kind,
                text: text.map(Arc::from),
                derived: None,
            },
        );
    }
    if cur.pos != payload.len() {
        return None;
    }
    Some(map)
}

pub(super) fn serialize_repo_cache(entries: &[DiskCacheWriteEntry]) -> Option<Vec<u8>> {
    let mut valid_count = 0u32;
    let mut est_bytes = MAGIC.len() + 4 + SHA256_LEN;
    for ent in entries {
        if encode_decode_kind(ent.decode_kind).is_none() {
            continue;
        }
        let text_bytes = ent.text.as_ref().map_or(0, |t| 4 + t.len());
        let entry_bytes = 4 + ent.rel_posix.len() + 8 + 16 + 24 + 1 + 1 + text_bytes;
        est_bytes = est_bytes.checked_add(entry_bytes)?;
        if est_bytes > MAX_REPO_CACHE_BYTES {
            return None;
        }
        valid_count = valid_count.checked_add(1)?;
    }

    let mut buf = Vec::with_capacity(est_bytes);
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&valid_count.to_le_bytes());
    for ent in entries {
        let Some(kind_byte) = encode_decode_kind(ent.decode_kind) else {
            continue;
        };
        let rel_len = u32::try_from(ent.rel_posix.len()).ok()?;
        buf.extend_from_slice(&rel_len.to_le_bytes());
        buf.extend_from_slice(ent.rel_posix.as_bytes());
        buf.extend_from_slice(&ent.fingerprint.len.to_le_bytes());
        buf.extend_from_slice(&ent.fingerprint.mtime_ns.to_le_bytes());
        for part in ent.stamp.0 {
            buf.extend_from_slice(&part.to_le_bytes());
        }
        buf.push(kind_byte);
        if let Some(ref text) = ent.text {
            let text_len = u32::try_from(text.len()).ok()?;
            buf.push(1);
            buf.extend_from_slice(&text_len.to_le_bytes());
            buf.extend_from_slice(text.as_bytes());
        } else {
            buf.push(0);
        }
    }
    let sig = sha256_bytes(&buf)?;
    buf.extend_from_slice(&sig);
    (buf.len() <= MAX_REPO_CACHE_BYTES).then_some(buf)
}

pub(super) fn load_repo_cache_in(
    cache_dir: &Path,
    workspace_root: &Path,
) -> HashMap<String, DiskCacheEntry> {
    read_cache_bytes(cache_dir, workspace_root, MAX_REPO_CACHE_BYTES as u64)
        .and_then(|raw| deserialize_repo_cache(&raw, None))
        .unwrap_or_default()
}

fn load_scoped_repo_cache_in<'a>(
    cache_dir: &Path,
    workspace_root: &Path,
    targets: impl Iterator<Item = (&'a str, u64)> + Clone,
    remaining_bytes: usize,
) -> HashMap<String, DiskCacheEntry> {
    // Allow at most twice the source bytes plus one page per avoided file read.
    // Oversized files are skipped by the decoder without reading their contents.
    let targets = targets.filter(|&(_, len)| len <= MAX_INDEXED_FILE_BYTES);
    let limit = targets
        .clone()
        .fold(0u64, |sum, (_, len)| sum.saturating_add(2 * len + 4096))
        .min(MAX_SCOPED_CACHE_BYTES)
        .min(remaining_bytes as u64);
    if limit == 0 {
        return HashMap::new();
    }
    let Some(raw) = read_cache_bytes(cache_dir, workspace_root, limit) else {
        return HashMap::new();
    };
    let wanted = targets.map(|(rel, _)| rel).collect();
    deserialize_repo_cache(&raw, Some(&wanted)).unwrap_or_default()
}

fn read_cache_bytes(cache_dir: &Path, workspace_root: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let path = cache_file_path(cache_dir, workspace_root);
    read_bounded_cache(&path, max_bytes)
}

fn read_bounded_cache(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > max_bytes {
        return None;
    }
    // A concurrent publisher can swap in a larger file after the size check.
    // Cap the actual read too, reserving one extra byte to detect a longer file.
    let file = fs::File::open(path).ok()?;
    let mut raw = Vec::with_capacity(meta.len() as usize + 1);
    file.take(meta.len() + 1).read_to_end(&mut raw).ok()?;
    (raw.len() as u64 == meta.len()).then_some(raw)
}

#[derive(Default)]
struct LegacyCacheStats {
    files: usize,
    bytes: u64,
    removed_files: usize,
    removed_bytes: u64,
}

enum CacheKind {
    Legacy,
    Current,
    Temporary,
}

fn cache_kind(name: &str) -> Option<CacheKind> {
    // V2 generations use a 16-character SHA-256 prefix in the file name.
    let is_key =
        |key: &str| key.len() == 16 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if let Some((key, version)) = name.split_once('.')
        && is_key(key)
    {
        return match version {
            "v1.bin" => Some(CacheKind::Legacy),
            "v2.bin" | "trace1.bin" => Some(CacheKind::Current),
            _ => None,
        };
    }
    let (pid, salt) = name
        .strip_prefix(".tmp-")?
        .strip_suffix(".bin")?
        .split_once('-')?;
    let valid_pid =
        matches!(pid.as_bytes().first(), Some(b'1'..=b'9')) && pid.parse::<u32>().is_ok();
    (valid_pid && is_key(salt)).then_some(CacheKind::Temporary)
}

// Publication and quota eviction must use the same lock across all roots in
// this private cache directory. Keep the lock file in place between saves.
struct LockedCacheDir<'a> {
    dir: &'a Path,
    _lock: fs::File,
}

fn try_lock_cache_dir(dir: &Path) -> std::io::Result<LockedCacheDir<'_>> {
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ_WRITE)
        .open(dir.join(CACHE_LOCK_FILE))?;
    let meta = lock.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::Error::other("invalid index cache lock file"));
    }
    lock.try_lock()?;
    Ok(LockedCacheDir { dir, _lock: lock })
}

fn remove_unchanged_cache(path: &Path, len: u64, modified: SystemTime) -> bool {
    // Older workers publishing V1 snapshots do not participate in the lock.
    fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_file()
            && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && meta.len() == len
            && meta.modified().ok() == Some(modified)
    }) && fs::remove_file(path).is_ok()
}

const MAX_LEGACY_REMOVALS_PER_PUBLISH: usize = 256;

struct LegacyCacheCandidate {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
}

fn remove_legacy_cache_candidates(
    candidates: Vec<LegacyCacheCandidate>,
    stats: &mut LegacyCacheStats,
    max_removals: usize,
) {
    for candidate in candidates.into_iter().take(max_removals) {
        if remove_unchanged_cache(&candidate.path, candidate.len, candidate.modified) {
            stats.removed_files += 1;
            stats.removed_bytes = stats.removed_bytes.saturating_add(candidate.len);
        }
    }
}

fn enforce_total_cache_cap_locked(
    cache: &LockedCacheDir<'_>,
    keep_file: &Path,
    now: SystemTime,
    max_bytes: u64,
) -> (LegacyCacheStats, Vec<LegacyCacheCandidate>) {
    let mut legacy = LegacyCacheStats::default();
    let mut legacy_removals: Vec<LegacyCacheCandidate> = Vec::new();
    let Ok(entries) = fs::read_dir(cache.dir) else {
        return (legacy, legacy_removals);
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    for ent in entries.flatten() {
        let Some(kind) = ent.file_name().to_str().and_then(cache_kind) else {
            continue;
        };
        let Ok(meta) = ent.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let len = meta.len();
        let modified = meta.modified().ok();
        let age = modified.and_then(|time| now.duration_since(time).ok());
        match kind {
            CacheKind::Legacy => {
                legacy.files += 1;
                legacy.bytes = legacy.bytes.saturating_add(len);
                if let Some(time) = modified
                    && age.is_some_and(|d| d > LEGACY_CACHE_AGE)
                {
                    legacy_removals.push(LegacyCacheCandidate {
                        path: ent.path(),
                        len,
                        modified: time,
                    });
                }
            }
            CacheKind::Temporary => {
                if let Some(time) = modified
                    && age.is_some_and(|d| d > STALE_TEMP_AGE)
                {
                    remove_unchanged_cache(&ent.path(), len, time);
                }
            }
            CacheKind::Current => {
                total = total.saturating_add(len);
                if let Some(time) = modified
                    && ent.path() != keep_file
                {
                    files.push((ent.path(), len, time));
                }
            }
        }
    }
    if total > max_bytes {
        files.sort_unstable_by_key(|(_, _, mtime)| *mtime);
        for (path, len, modified) in files {
            if remove_unchanged_cache(&path, len, modified) {
                total = total.saturating_sub(len);
                if total <= max_bytes {
                    break;
                }
            }
        }
    }
    (legacy, legacy_removals)
}

#[cfg(test)]
fn enforce_total_cache_cap(
    cache: &LockedCacheDir<'_>,
    keep_file: &Path,
    now: SystemTime,
    max_bytes: u64,
) -> LegacyCacheStats {
    let (mut legacy, legacy_removals) =
        enforce_total_cache_cap_locked(cache, keep_file, now, max_bytes);
    remove_legacy_cache_candidates(legacy_removals, &mut legacy, usize::MAX);
    legacy
}

struct Snapshot {
    dir: CacheDir,
    root: PathBuf,
    entries: Vec<DiskCacheWriteEntry>,
    generation: u64,
    retry: Option<Arc<AtomicBool>>,
}

enum SaveOutcome {
    Published,
    Uncacheable,
    Retry,
}

impl Snapshot {
    fn save(mut self) {
        let outcome =
            save_repo_cache_with_gen(&self.dir, &self.root, &self.entries, self.generation);
        if !matches!(outcome, SaveOutcome::Retry) {
            self.retry = None;
        }
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let mut latest = LATEST_SAVE_GEN.get_or_init(Default::default).lock();
        if latest.get(&self.root) == Some(&self.generation) {
            if let Some(dirty) = &self.retry {
                dirty.store(true, Ordering::Release);
            }
            latest.remove(&self.root);
        }
    }
}

#[derive(Default)]
struct SaveQueue {
    running: bool,
    pending: VecDeque<Snapshot>,
}

impl SaveQueue {
    const MAX_PENDING_ROOTS: usize = MAX_TOTAL_CACHE_BYTES / MAX_REPO_CACHE_BYTES;

    fn enqueue(&mut self, snapshot: Snapshot) -> Result<Option<Snapshot>, Snapshot> {
        if let Some(slot) = self.pending.iter_mut().find(|s| s.root == snapshot.root) {
            return Ok(Some(std::mem::replace(slot, snapshot)));
        }
        // Preserve FIFO progress for admitted roots under sustained multi-root load.
        if self.pending.len() == Self::MAX_PENDING_ROOTS {
            return Err(snapshot);
        }
        self.pending.push_back(snapshot);
        Ok(None)
    }

    fn take_next(&mut self) -> Option<Snapshot> {
        let next = self.pending.pop_front();
        self.running = next.is_some();
        next
    }
}

pub(super) fn save_repo_cache(
    dir: impl Into<CacheDir>,
    workspace_root: &Path,
    entries: Vec<DiskCacheWriteEntry>,
    synchronous: bool,
    dirty: Arc<AtomicBool>,
) {
    static QUEUE: OnceLock<Mutex<SaveQueue>> = OnceLock::new();
    let root = canonicalize_best_effort(workspace_root);
    let queue = QUEUE.get_or_init(Default::default);
    // Assign generations and replace pending work in the same order. Keep large
    // snapshot drops and disk IO outside the queue lock.
    let mut state = queue.lock();
    // The repo sync lock serializes submissions. A later edit can set this
    // flag again while IO is in flight, so completion must never clear it.
    dirty.store(false, Ordering::Release);
    let snapshot = Snapshot {
        generation: next_save_generation(root.clone()),
        retry: Some(dirty),
        root,
        dir: dir.into(),
        entries,
    };
    if synchronous {
        drop(state);
        snapshot.save();
        return;
    }
    let replaced = match state.enqueue(snapshot) {
        Ok(replaced) => replaced,
        // Apply backpressure rather than discarding a corrective refresh.
        Err(overflow) => {
            drop(state);
            overflow.save();
            return;
        }
    };
    if state.running {
        drop(state);
        return;
    }
    state.running = true;
    drop(state);
    drop(replaced);
    let result = std::thread::Builder::new()
        .name("agyrs-cache".into())
        .spawn(move || {
            loop {
                let Some(next) = queue.lock().take_next() else {
                    break;
                };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| next.save()));
            }
        });
    if result.is_err() {
        // Drain outside the lock if the OS could not start a worker.
        let backlog = std::mem::take(&mut *queue.lock());
        for snapshot in backlog.pending {
            snapshot.save();
        }
    }
}

fn save_repo_cache_with_gen(
    location: &CacheDir,
    workspace_root: &Path,
    entries: &[DiskCacheWriteEntry],
    save_gen: u64,
) -> SaveOutcome {
    let cache_dir = &location.path;
    if !is_safe_private_storage_dir(cache_dir, workspace_root) {
        return SaveOutcome::Retry;
    }
    if !is_latest_save_generation(workspace_root, save_gen) {
        return SaveOutcome::Uncacheable;
    }
    let encoded = serialize_repo_cache(entries);
    let Some(encoded) = encoded else {
        // Path and metadata overhead also count toward the serialized limit.
        // Only a changed snapshot can become eligible again.
        return SaveOutcome::Uncacheable;
    };
    if !is_latest_save_generation(workspace_root, save_gen) {
        return SaveOutcome::Uncacheable;
    }
    let final_path = cache_file_path(cache_dir, workspace_root);
    publish_cache_file(
        &final_path,
        |file| file.write_all(&encoded),
        || is_latest_save_generation(workspace_root, save_gen),
    )
}

// A buffered producer can bypass its buffer for a large string. Limit each
// physical write and cancellation interval even for a single write_all call.
const TRACE_WRITE_CHUNK: usize = 64 * 1024;

struct TraceWriter<'a> {
    file: &'a mut fs::File,
    digest: Sha256,
    remaining: Option<usize>,
    can_save: &'a dyn Fn() -> bool,
}

impl Write for TraceWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // Keep the stream failed if a producer ignores an earlier write error.
        let remaining = self
            .remaining
            .take()
            .ok_or_else(|| std::io::Error::other("failed trace stream"))?;
        if bytes.len() > remaining {
            return Err(std::io::Error::other("trace snapshot too large"));
        }
        if !(self.can_save)() {
            return Err(std::io::Error::other("trace snapshot cancelled"));
        }
        let chunk = &bytes[..bytes.len().min(TRACE_WRITE_CHUNK)];
        self.file.write_all(chunk)?;
        self.digest.update(chunk);
        self.remaining = Some(remaining - chunk.len());
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

fn publish_trace_cache(
    path: &Path,
    can_save: &dyn Fn() -> bool,
    write: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
) -> bool {
    let stage = |file: &mut fs::File| {
        let mut out = TraceWriter {
            file,
            digest: Sha256::new(),
            remaining: Some(RepoHandle::MAX_TRACE_CACHE_BYTES),
            can_save,
        };
        write(&mut out)?;
        if out.remaining.is_none() {
            return Err(std::io::Error::other("failed trace stream"));
        }
        out.file.write_all(&out.digest.finalize())
    };
    matches!(
        publish_cache_file(path, stage, can_save),
        SaveOutcome::Published
    )
}

fn publish_cache_file(
    final_path: &Path,
    write: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
    current: impl FnOnce() -> bool,
) -> SaveOutcome {
    let Some(cache_dir) = final_path.parent() else {
        return SaveOutcome::Retry;
    };
    if fs::create_dir_all(cache_dir).is_err() {
        return SaveOutcome::Retry;
    }
    let Ok(dir_meta) = fs::symlink_metadata(cache_dir) else {
        return SaveOutcome::Retry;
    };
    if !dir_meta.is_dir() || dir_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return SaveOutcome::Retry;
    }

    let salt = RandomState::new().hash_one((std::process::id(), SystemTime::now()));
    let tmp_path = cache_dir.join(format!(".tmp-{}-{salt:016x}.bin", std::process::id()));
    let staged = OpenOptions::new()
        .create_new(true)
        .write(true)
        .share_mode(FILE_SHARE_READ_WRITE)
        .open(&tmp_path);
    let Ok(mut staged) = staged else {
        return SaveOutcome::Retry;
    };
    let write_res = (|| -> std::io::Result<(LegacyCacheStats, Vec<LegacyCacheCandidate>)> {
        write(&mut staged)?;
        staged.flush()?;
        // Keep the staged name pinned against stale-temp cleanup until we own
        // the directory. Contention leaves the newest snapshot dirty for retry.
        let cache = try_lock_cache_dir(cache_dir)?;
        drop(staged);
        if !current() {
            return Err(std::io::Error::other("superseded disk cache generation"));
        }
        agyrs_win32::win32::replace_file_posix(&tmp_path, final_path)?;
        Ok(enforce_total_cache_cap_locked(
            &cache,
            final_path,
            SystemTime::now(),
            MAX_TOTAL_CACHE_BYTES as u64,
        ))
    })();
    match write_res {
        Ok((mut legacy_stats, legacy_removals)) => {
            remove_legacy_cache_candidates(
                legacy_removals,
                &mut legacy_stats,
                MAX_LEGACY_REMOVALS_PER_PUBLISH,
            );
            SaveOutcome::Published
        }
        Err(_) => {
            let _ = fs::remove_file(&tmp_path);
            SaveOutcome::Retry
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::canonicalize_best_effort;
    use crate::workspace::{FileAstCache, SearchContentScope, TrigramQueryResult};

    #[test]
    fn disk_cache_env_flag_applies_default_overrides_and_fails_closed() {
        assert!(resolve_disk_cache_flag(Ok(None), true));
        assert!(!resolve_disk_cache_flag(Ok(None), false));
        assert!(resolve_disk_cache_flag(Ok(Some(true)), true));
        assert!(resolve_disk_cache_flag(Ok(Some(true)), false));
        assert!(!resolve_disk_cache_flag(Ok(Some(false)), true));
        assert!(!resolve_disk_cache_flag(Ok(Some(false)), false));
        assert!(!resolve_disk_cache_flag(Err("invalid".into()), true));
        assert!(!resolve_disk_cache_flag(Err("invalid".into()), false));
    }

    #[test]
    fn pending_snapshots_coalesce_without_starving_other_roots() {
        let mut queue = SaveQueue::default();
        let snapshot = |root: &str, generation| Snapshot {
            retry: None,
            dir: PathBuf::from("data").into(),
            root: root.into(),
            entries: Vec::new(),
            generation,
        };
        assert!(queue.enqueue(snapshot("a", 1)).is_ok());
        assert_eq!(queue.take_next().unwrap().generation, 1);
        assert!(queue.running);
        assert!(queue.enqueue(snapshot("a", 2)).is_ok());
        assert!(queue.enqueue(snapshot("b", 3)).is_ok());
        assert!(matches!(queue.enqueue(snapshot("a", 4)), Ok(Some(old)) if old.generation == 2));
        assert_eq!(queue.take_next().unwrap().generation, 4);
        assert_eq!(queue.take_next().unwrap().generation, 3);
        assert!(queue.take_next().is_none());
        assert!(!queue.running);

        for id in 0..SaveQueue::MAX_PENDING_ROOTS {
            assert!(queue.enqueue(snapshot(&id.to_string(), 1)).is_ok());
        }
        let mut overflow = snapshot("extra", 2);
        let text: Arc<str> = Arc::from("retained");
        let weak = Arc::downgrade(&text);
        overflow.entries.push(DiskCacheWriteEntry {
            stamp: Default::default(),
            rel_posix: "extra.rs".into(),
            fingerprint: FileFingerprint::INVALID,
            decode_kind: IndexedDecodeKind::Utf8,
            text: Some(text),
        });
        assert!(queue.enqueue(overflow).is_err());
        assert!(weak.upgrade().is_none());
        assert_eq!(queue.pending.len(), SaveQueue::MAX_PENDING_ROOTS);
    }

    #[test]
    fn full_queue_returns_corrective_write_for_immediate_publication() {
        let mut queue = SaveQueue::default();
        for id in 0..SaveQueue::MAX_PENDING_ROOTS {
            queue.pending.push_back(Snapshot {
                retry: None,
                root: id.to_string().into(),
                dir: PathBuf::from("data").into(),
                entries: Vec::new(),
                generation: 1,
            });
        }
        let root = canonicalize_best_effort(&make_temp_dir("overflow"));
        let dir = make_temp_dir("overflow-cache");
        let file = root.join("entry.rs");
        fs::write(&file, "fresh").unwrap();
        let fp = FileFingerprint::from_path(&file).unwrap();
        let entries = |text: &str| {
            vec![DiskCacheWriteEntry {
                stamp: FileChangeStamp::for_path(&file, fp).unwrap_or_default(),
                rel_posix: "entry.rs".into(),
                fingerprint: fp,
                decode_kind: IndexedDecodeKind::Utf8,
                text: Some(Arc::from(text)),
            }]
        };
        save_repo_cache(dir.clone(), &root, entries("stale"), true, Arc::default());
        let correction = Snapshot {
            retry: None,
            root: root.clone(),
            dir: dir.clone().into(),
            entries: entries("fresh"),
            generation: next_save_generation(root.clone()),
        };
        let Err(overflow) = queue.enqueue(correction) else {
            panic!("expected backpressure")
        };
        overflow.save();
        let cold = RepoHandle::new(
            root.clone(),
            1024 * 1024,
            Arc::new(FileAstCache::new(1024)),
            1,
            None,
        );
        cold.full_catalog_sync_with_cache_dir(false, true, &[], &HashMap::new(), Some(&dir));
        assert_eq!(cold.content_read_count(), 0);
        assert_eq!(cold.read_state().files[0].text.as_deref(), Some("fresh"));
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agyrs-disk-cache-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn trace_stream_preserves_checksum_and_discards_failed_staging() {
        let dir = make_temp_dir("trace-stream");
        let path = dir.join("0123456789abcdef.trace1.bin");
        let data = vec![0x52; TRACE_WRITE_CHUNK * 3 + 5];
        assert!(publish_trace_cache(&path, &|| true, |out| {
            out.write_all(&data[..3])?;
            out.write_all(&data[3..])
        }));
        let saved = fs::read(&path).unwrap();
        assert_eq!(&saved[..data.len()], &data);
        assert_eq!(saved[data.len()..], crate::rev::sha256_bytes(&data));

        assert!(!publish_trace_cache(&path, &|| true, |out| {
            out.write_all(b"prefix")?;
            Err(std::io::Error::other("serialization failed"))
        }));
        let checks = std::cell::Cell::new(0);
        let allow_first = || checks.replace(checks.get() + 1) == 0;
        assert!(!publish_trace_cache(&path, &allow_first, |out| {
            let result = out.write_all(&data);
            assert!(result.is_err());
            result
        }));
        checks.set(0);
        assert!(!publish_trace_cache(&path, &allow_first, |out| out.write_all(b"late")));
        assert!(!publish_trace_cache(&path, &|| true, |out| {
            out.write_all(b"x")?;
            assert!(
                out.write_all(&vec![0; RepoHandle::MAX_TRACE_CACHE_BYTES])
                    .is_err()
            );
            Ok(())
        }));
        assert_eq!(fs::read(&path).unwrap(), saved);
        assert!(fs::read_dir(&dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tmp-")
        }));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_cache_age_and_stats_are_independent_of_v2_pressure() {
        assert_eq!(LEGACY_CACHE_AGE, Duration::from_secs(24 * 60 * 60));
        let dir = make_temp_dir("retention");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let old = now - LEGACY_CACHE_AGE - Duration::from_secs(1);
        let seed = |name: &str, timestamp| {
            let path = dir.join(name);
            fs::write(&path, b"data").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(timestamp)
                .unwrap();
            path
        };
        let expired = seed("0123456789abcdef.v1.bin", old);
        let recent = seed("1000000000000000.v1.bin", now - LEGACY_CACHE_AGE);
        let future = seed("2000000000000000.v1.bin", now + Duration::from_secs(1));
        let keep = seed("0123456789abcdef.v2.bin", old);
        let current = seed("3000000000000000.v2.bin", now);
        let stale_temp = seed(".tmp-12-0123456789abcdef.bin", old);
        let fresh_temp = seed(".tmp-12-aaaaaaaaaaaaaaaa.bin", now);
        let unrelated = [
            "notes.v1.bin",
            "0123456789abcde.v1.bin",
            "0123456789abcdef0.v1.bin",
            "0123456789abcdeG.v1.bin",
            "1123456789ABCDEF.v1.bin",
            "0123456789abcdef.v1.bin.backup",
            ".tmp-other.v1.bin",
            ".tmp-12-other.bin",
            "notes.v2.bin",
            "0123456789abcdef.v3.bin",
        ]
        .map(|name| seed(name, old));
        let folder = dir.join("aaaaaaaaaaaaaaaa.v1.bin");
        fs::create_dir(&folder).unwrap();

        let cache = try_lock_cache_dir(&dir).unwrap();
        let stats = enforce_total_cache_cap(&cache, &keep, now, 8);
        assert_eq!(stats.files, 3);
        assert_eq!(stats.bytes, 12);
        assert_eq!(stats.removed_files, 1);
        assert_eq!(stats.removed_bytes, 4);
        assert!(!expired.exists());
        assert!(!stale_temp.exists());
        assert!(current.is_file() && keep.is_file());

        let again = enforce_total_cache_cap(&cache, &keep, now, 4);
        assert_eq!(again.files, 2);
        assert_eq!(again.removed_bytes, 0);
        assert!(!current.exists());
        assert!(keep.is_file() && recent.is_file() && future.is_file());
        assert!(fresh_temp.is_file() && folder.is_dir());
        assert!(unrelated.iter().all(|p| p.is_file()));
        drop(cache);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn blocked_legacy_cache_is_counted_and_retried_without_charging_v2() {
        let dir = make_temp_dir("legacy-retry");
        let legacy = dir.join("0000000000000001.v1.bin");
        let current = dir.join("0000000000000002.v2.bin");
        let keep = dir.join("0000000000000003.v2.bin");
        fs::write(&legacy, b"legacy").unwrap();
        fs::write(&current, b"data").unwrap();
        fs::write(&keep, b"data").unwrap();
        let now = fs::metadata(&legacy).unwrap().modified().unwrap()
            + LEGACY_CACHE_AGE
            + Duration::from_secs(1);
        let reader = fs::File::options()
            .read(true)
            .share_mode(1)
            .open(&legacy)
            .unwrap();
        let cache = try_lock_cache_dir(&dir).unwrap();
        let stats = enforce_total_cache_cap(&cache, &keep, now, 8);
        assert_eq!((stats.files, stats.bytes), (1, 6));
        assert_eq!((stats.removed_files, stats.removed_bytes), (0, 0));
        assert!(legacy.exists() && current.exists() && keep.exists());
        drop(reader);
        let retry = enforce_total_cache_cap(&cache, &keep, now, 8);
        assert_eq!((retry.removed_files, retry.removed_bytes), (1, 6));
        assert!(!legacy.exists() && current.exists() && keep.exists());
        drop(cache);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn competing_process_defers_publication_and_eviction_until_retry() {
        use std::sync::mpsc;

        const CHILD: &str = "AGYRS_TEST_CACHE_PUBLISHER";
        let thread = std::thread::current();
        let test = thread.name().expect("libtest case name");
        if std::env::var(CHILD).as_deref() == Ok(test) {
            let base = std::env::temp_dir();
            let dir = base.join("cache");
            let root = base.join("repo");
            assert_eq!(fs::read(cache_file_path(&dir, &root)).unwrap(), b"previous");
            let dirty = Arc::new(AtomicBool::new(false));
            save_repo_cache(dir, &root, Vec::new(), true, Arc::clone(&dirty));
            assert!(dirty.load(Ordering::Acquire), "contended save must retry");
            return;
        }

        let base = make_temp_dir("publish-race");
        let root = base.join("repo");
        let dir = base.join("cache");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&dir).unwrap();
        let current = cache_file_path(&dir, &root);
        fs::write(&current, b"previous").unwrap();
        let legacy = dir.join("0123456789abcdef.v1.bin");
        fs::File::create(&legacy)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
            .unwrap();

        // Pause an evictor after enumeration. A different process must return
        // without replacing its candidate or starting any cleanup of its own.
        let guard = try_lock_cache_dir(&dir).unwrap();
        let before = fs::metadata(&current).unwrap();
        let mut contender = std::process::Command::new(std::env::current_exe().unwrap());
        contender
            .args(["--exact", test])
            .env(CHILD, test)
            .env("AGYRS_PLUGIN_DATA", &base)
            .env("PLUGIN_DATA", &base)
            .env("TMP", &base)
            .env("TEMP", &base)
            .env("TMPDIR", &base)
            .current_dir(&base);
        let output = std::thread::scope(|scope| {
            let (send, receive) = mpsc::channel();
            scope.spawn(move || {
                let _ = send.send(contender.output());
            });
            let result = receive.recv_timeout(Duration::from_secs(10));
            drop(guard);
            result
                .expect("publisher waited for the cache lock")
                .unwrap()
        });
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(&current).unwrap(), b"previous");
        assert_eq!(
            fs::metadata(&current).unwrap().modified().unwrap(),
            before.modified().unwrap()
        );
        assert!(legacy.exists() && dir.join(CACHE_LOCK_FILE).is_file());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3, "leaked staged file");

        let dirty = Arc::new(AtomicBool::new(true));
        save_repo_cache(dir, &root, Vec::new(), true, Arc::clone(&dirty));
        assert!(!dirty.load(Ordering::Acquire));
        assert_eq!(
            fs::read(current).unwrap(),
            serialize_repo_cache(&[]).unwrap()
        );
        assert!(!legacy.exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn publication_keeps_open_readers_and_reaps_legacy_cache() {
        let root = make_temp_dir("replace");
        let dir = make_temp_dir("replace-cache");
        let path = cache_file_path(&dir, &root);
        fs::write(&path, b"previous").unwrap();
        let mut reader = fs::File::open(&path).unwrap();
        let legacy = dir.join(format!("{}.v1.bin", short_path_hash(&root)));
        fs::File::create(&legacy)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
            .unwrap();
        save_repo_cache(dir.clone(), &root, Vec::new(), true, Arc::default());
        let mut before = Vec::new();
        reader.read_to_end(&mut before).unwrap();
        assert_eq!(before, b"previous");
        assert_eq!(fs::read(path).unwrap(), serialize_repo_cache(&[]).unwrap());
        assert!(!legacy.exists());
        drop(reader);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    fn open_repo(root: &Path, budget: usize) -> RepoHandle {
        RepoHandle::new(
            root.to_owned(),
            budget,
            Arc::new(FileAstCache::new(1024)),
            1,
            None,
        )
    }

    #[test]
    fn scoped_windows_reuse_only_requested_text_and_preserve_the_full_snapshot() {
        let root = canonicalize_best_effort(&make_temp_dir("scoped"));
        let dir = make_temp_dir("scoped-cache");
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "fn selected() {}").unwrap();
        fs::write(root.join("src/notes.md"), "unrelated").unwrap();
        fs::write(root.join("b.rs"), "fn another() {}").unwrap();
        let open = || open_repo(&root, 1024 * 1024);
        let seed = open();
        seed.full_catalog_sync_with_cache_dir(false, true, &[], &HashMap::new(), Some(&dir));
        assert_eq!(seed.content_read_count(), 3);
        let path = cache_file_path(&dir, &root);
        let snapshot = fs::read(&path).unwrap();
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();

        let src = [SearchContentScope::new("src", Some("rust")).unwrap()];
        let rust = [SearchContentScope::new("", Some("rust")).unwrap()];
        for catalog_first in [false, true] {
            let repo = open();
            let search = |scopes: &[SearchContentScope]| {
                if catalog_first {
                    repo.populate_with_cache(scopes, Some(&dir));
                } else {
                    repo.full_catalog_sync_with_cache_dir(
                        false,
                        true,
                        scopes,
                        &HashMap::new(),
                        Some(&dir),
                    );
                }
            };
            if catalog_first {
                repo.full_catalog_sync(true, false);
            }
            search(&src);
            assert_eq!(repo.content_read_count(), 0);
            {
                let state = repo.read_state();
                let selected = &state.files[state.path_to_idx["src/a.rs"]];
                assert_eq!(selected.text.as_deref(), Some("fn selected() {}"));
                assert_eq!(state.content_bytes, "fn selected() {}".len());
                assert!(!state.content_loaded);
                assert!(state.covers_request(&src));
                assert!(!state.covers_request(&rust));
                assert!(matches!(
                    state.trigrams.as_ref().unwrap().query_literal("selected", true),
                    TrigramQueryResult::Candidates(ids) if ids == [selected.id]
                ));
            }
            search(&rust);
            assert_eq!(repo.content_read_count(), 0);
            let state = repo.read_state();
            assert_eq!(
                state.files[state.path_to_idx["b.rs"]].text.as_deref(),
                Some("fn another() {}")
            );
            assert_eq!(
                state.files[state.path_to_idx["src/notes.md"]].decode_kind,
                IndexedDecodeKind::Unloaded
            );
            assert!(!state.content_loaded);
            assert!(state.covers_request(&rust));
            assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), stamp);
            assert_eq!(fs::read(&path).unwrap(), snapshot);
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scoped_extension_reserves_resident_index_bytes_on_both_paths() {
        const BUDGET: usize = 200;
        let root = canonicalize_best_effort(&make_temp_dir("scoped-resident"));
        let dir = make_temp_dir("scoped-resident-cache");
        fs::write(root.join("a.rs"), "abc").unwrap();
        fs::write(root.join("b.md"), "x").unwrap();
        let seed = open_repo(&root, 1024 * 1024);
        seed.full_catalog_sync_with_cache_dir(false, true, &[], &HashMap::new(), Some(&dir));
        let snapshot_bytes = fs::metadata(cache_file_path(&dir, &root)).unwrap().len() as usize;
        assert_eq!(snapshot_bytes, 172);
        let scopes = [
            SearchContentScope::new("", Some("rust")).unwrap(),
            SearchContentScope::new("", Some("md")).unwrap(),
        ];
        for watched in [true, false] {
            let repo = open_repo(&root, BUDGET);
            let rescan = |requested: &[SearchContentScope]| {
                repo.full_catalog_sync_with_cache_dir(
                    watched,
                    true,
                    requested,
                    &HashMap::new(),
                    Some(&dir),
                );
            };
            rescan(&scopes[..1]);
            assert_eq!(repo.content_read_count(), 0);
            {
                let state = repo.read_state();
                let index = state.trigrams.as_ref().unwrap();
                assert_eq!(state.content_bytes, 3);
                assert!(BUDGET - (state.content_bytes + index.approx_bytes()) < snapshot_bytes);
            }
            if watched {
                repo.populate_with_cache(&scopes, Some(&dir));
            } else {
                rescan(&scopes);
            }
            assert_eq!(repo.content_read_count(), 1, "watched={watched}");
            let state = repo.read_state();
            assert!(state.covers_request(&scopes));
            assert_eq!(
                state.files[state.path_to_idx["b.md"]].text.as_deref(),
                Some("x")
            );
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scoped_load_checks_stamps_and_exclusions_even_with_matching_fingerprints() {
        let root = canonicalize_best_effort(&make_temp_dir("scoped-stamp"));
        let dir = make_temp_dir("scoped-stamp-cache");
        let mut entries = Vec::new();
        for (name, cached) in [
            ("changed.rs", "outdate.rs"),
            ("excluded.rs", "obsolete.rs"),
            ("stable.rs", "stable.rs"),
        ] {
            let file = root.join(name);
            fs::write(&file, name).unwrap();
            let fingerprint = FileFingerprint::from_path(&file).unwrap();
            let mut stamp = FileChangeStamp::for_path(&file, fingerprint).unwrap();
            if name == "changed.rs" {
                stamp.0[2] ^= 1;
            }
            entries.push(DiskCacheWriteEntry {
                rel_posix: name.to_owned(),
                fingerprint,
                stamp,
                decode_kind: IndexedDecodeKind::Utf8,
                text: Some(Arc::from(cached)),
            });
        }
        save_repo_cache(dir.clone(), &root, entries, true, Arc::default());
        let scopes = [SearchContentScope::new("", Some("rs")).unwrap()];
        for watched in [false, true] {
            let repo = open_repo(&root, 1024 * 1024);
            repo.full_catalog_sync(watched, false);
            let dirty = HashSet::from([root.join("excluded.rs")]);
            assert!(!repo.apply_incremental_dirty_paths(&dirty));
            if watched {
                repo.populate_with_cache(&scopes, Some(&dir));
            } else {
                repo.full_catalog_sync_with_cache_dir(
                    false,
                    true,
                    &scopes,
                    &HashMap::new(),
                    Some(&dir),
                );
            }
            assert_eq!(repo.content_read_count(), 2);
            let state = repo.read_state();
            assert!(state.disk_snapshot_dirty.load(Ordering::Acquire));
            for file in &state.files {
                assert_eq!(file.text.as_deref(), Some(file.rel_posix.as_str()));
            }
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scoped_cache_limits_reads_and_validates_unselected_records() {
        let root = canonicalize_best_effort(&make_temp_dir("scoped-limit"));
        let dir = make_temp_dir("scoped-limit-cache");
        fs::write(root.join("a.md"), "a".repeat(8192)).unwrap();
        let tiny_text = "fn tiny() {}";
        fs::write(root.join("b.rs"), tiny_text).unwrap();
        let seed = open_repo(&root, 1024 * 1024);
        seed.full_catalog_sync_with_cache_dir(false, true, &[], &HashMap::new(), Some(&dir));
        let path = cache_file_path(&dir, &root);
        let mut raw = fs::read(&path).unwrap();
        let load = |name, len, budget| {
            load_scoped_repo_cache_in(&dir, &root, std::iter::once((name, len)), budget)
        };
        assert!(load("b.rs", tiny_text.len() as u64, usize::MAX).is_empty());
        assert!(load("a.md", MAX_INDEXED_FILE_BYTES + 1, usize::MAX).is_empty());
        assert!(load("a.md", 8192, raw.len() - 1).is_empty());
        let filtered = load("a.md", 8192, raw.len());
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered["a.md"].text.as_ref().unwrap().len(), 8192);

        let narrow = open_repo(&root, 1024 * 1024);
        let rust = [SearchContentScope::new("", Some("rs")).unwrap()];
        narrow.full_catalog_sync_with_cache_dir(false, true, &rust, &HashMap::new(), Some(&dir));
        assert_eq!(narrow.content_read_count(), 1);
        assert_eq!(narrow.read_state().content_bytes, tiny_text.len());
        let tiny = open_repo(&root, 8);
        tiny.full_catalog_sync(true, false);
        tiny.populate_with_cache(&rust, Some(&dir));
        assert!(tiny.read_state().content_partial);
        assert_eq!(fs::read(&path).unwrap(), raw);

        // Corrupt the last (unselected) text. Both the digest and record validation apply.
        let payload_len = raw.len() - SHA256_LEN;
        raw[payload_len - 1] ^= 1;
        fs::write(&path, &raw).unwrap();
        assert!(load("a.md", 8192, usize::MAX).is_empty());
        let fallback = open_repo(&root, 1024 * 1024);
        let markdown = [SearchContentScope::new("", Some("md")).unwrap()];
        fallback.full_catalog_sync(true, false);
        fallback.populate_with_cache(&markdown, Some(&dir));
        assert_eq!(fallback.content_read_count(), 1);
        assert_eq!(fallback.read_state().content_bytes, 8192);
        assert_eq!(fs::read(&path).unwrap(), raw);

        raw[payload_len - 1] = 0xff;
        let digest = crate::rev::sha256_bytes(&raw[..payload_len]);
        raw[payload_len..].copy_from_slice(&digest);
        fs::write(&path, &raw).unwrap();
        assert!(load("a.md", 8192, usize::MAX).is_empty());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cold_load_rejects_unverified_or_mismatched_stamps_on_both_paths() {
        let root = canonicalize_best_effort(&make_temp_dir("stamp"));
        let dir = make_temp_dir("stamp-cache");
        let file = root.join("entry.rs");
        fs::write(&file, "fn fresh() {}").unwrap();
        let fingerprint = FileFingerprint::from_path(&file).unwrap();
        let mut changed = FileChangeStamp::for_path(&file, fingerprint).unwrap();
        assert_eq!(
            Some(changed.0),
            agyrs_win32::win32::file_change_stamp(&fs::File::open(&file).unwrap())
        );
        changed.0[2] ^= 1;
        for stamp in [FileChangeStamp::default(), changed] {
            for catalog_first in [true, false] {
                let entries = vec![DiskCacheWriteEntry {
                    rel_posix: "entry.rs".into(),
                    fingerprint,
                    stamp,
                    decode_kind: IndexedDecodeKind::Utf8,
                    text: Some(Arc::from("fn stale() {}")),
                }];
                save_repo_cache(dir.clone(), &root, entries, true, Arc::default());
                let cold = RepoHandle::new(
                    root.clone(),
                    1024 * 1024,
                    Arc::new(FileAstCache::new(1024)),
                    1,
                    None,
                );
                cold.full_catalog_sync_with_cache_dir(
                    false,
                    !catalog_first,
                    &[],
                    &HashMap::new(),
                    Some(&dir),
                );
                if catalog_first {
                    cold.populate_with_cache(&[], Some(&dir));
                }
                assert_eq!(cold.content_read_count(), 1);
                assert_eq!(
                    cold.read_state().files[0].text.as_deref(),
                    Some("fn fresh() {}")
                );
                assert_eq!(
                    load_repo_cache_in(&dir, &root)["entry.rs"].text.as_deref(),
                    Some("fn fresh() {}")
                );
            }
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn idle_reuse_refreshes_disk_after_incremental_edit_with_restored_mtime() {
        let root = make_temp_dir("idle");
        let dir = make_temp_dir("idle-cache");
        let file = root.join("entry.rs");
        fs::write(&file, "fn first() {}").unwrap();
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        let open = || {
            RepoHandle::new(
                canonicalize_best_effort(&root),
                1024 * 1024,
                Arc::new(FileAstCache::new(1024)),
                1,
                None,
            )
        };
        let sync = |repo: &RepoHandle| {
            repo.full_catalog_sync_with_cache_dir(true, true, &[], &HashMap::new(), Some(&dir));
        };
        let repo = open();
        sync(&repo);
        fs::write(&file, "fn later() {}").unwrap();
        assert!(!repo.apply_incremental_dirty_paths(
            &[canonicalize_best_effort(&file)].into_iter().collect()
        ));
        let retained = repo.read_state().files[0].text.clone().unwrap();
        assert_eq!(&*retained, "fn later() {}");
        {
            let mut state = repo.state.write();
            state.watcher_active = false;
            state.files[0].fingerprint = FileFingerprint::INVALID;
        }
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        sync(&repo);
        assert!(Arc::ptr_eq(
            &retained,
            repo.read_state().files[0].text.as_ref().unwrap()
        ));
        let cold = open();
        sync(&cold);
        assert_eq!(cold.content_read_count(), 0);
        assert_eq!(
            cold.read_state().files[0].text.as_deref(),
            Some("fn later() {}")
        );
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_overflow_does_not_schedule_an_unchanged_retry() {
        let root = make_temp_dir("overflow-retry");
        let dir = make_temp_dir("overflow-retry-cache");
        let dirty = Arc::new(AtomicBool::new(true));
        let entry = DiskCacheWriteEntry {
            stamp: Default::default(),
            rel_posix: "entry.rs".into(),
            fingerprint: FileFingerprint::INVALID,
            decode_kind: IndexedDecodeKind::Utf8,
            text: Some(Arc::from("a".repeat(MAX_REPO_CACHE_BYTES / 128 - 1))),
        };
        save_repo_cache(
            dir.clone(),
            &root,
            vec![entry; 128],
            true,
            Arc::clone(&dirty),
        );
        assert!(!dirty.load(Ordering::Acquire));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_publication_retries_on_unchanged_sync() {
        let root = make_temp_dir("retry");
        let parent = make_temp_dir("retry-cache");
        let dir = parent.join("blocked");
        fs::write(&dir, "occupied").unwrap();
        fs::write(root.join("entry.rs"), "fn fresh() {}").unwrap();
        let repo = RepoHandle::new(
            canonicalize_best_effort(&root),
            1024 * 1024,
            Arc::new(FileAstCache::new(1024)),
            1,
            None,
        );
        let sync =
            || repo.full_catalog_sync_with_cache_dir(false, true, &[], &HashMap::new(), Some(&dir));
        sync();
        assert!(
            repo.read_state()
                .disk_snapshot_dirty
                .load(Ordering::Acquire)
        );
        fs::remove_file(&dir).unwrap();
        sync();
        assert!(
            !repo
                .read_state()
                .disk_snapshot_dirty
                .load(Ordering::Acquire)
        );
        assert_eq!(
            load_repo_cache_in(&dir, repo.root())["entry.rs"]
                .text
                .as_deref(),
            Some("fn fresh() {}")
        );
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn unchanged_sync_keeps_published_snapshot_after_edit_and_idle_restart() {
        let root = make_temp_dir("unchanged");
        let dir = make_temp_dir("unchanged-cache");
        let file = root.join("entry.rs");
        fs::write(&file, "fn first() {}").unwrap();
        let repo = RepoHandle::new(
            canonicalize_best_effort(&root),
            1024 * 1024,
            Arc::new(FileAstCache::new(1024)),
            1,
            None,
        );
        let sync = |watched| {
            repo.full_catalog_sync_with_cache_dir(watched, true, &[], &HashMap::new(), Some(&dir))
        };
        sync(false);
        fs::write(&file, "fn updated() {}").unwrap();
        sync(false);
        let cache = cache_file_path(&dir, repo.root());
        let stamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        fs::File::options()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        for watched in [false, false, true, true] {
            if watched {
                let mut state = repo.state.write();
                state.watcher_active = false;
                state.files[0].fingerprint = FileFingerprint::INVALID;
            }
            sync(watched);
            assert_eq!(fs::metadata(&cache).unwrap().modified().unwrap(), stamp);
        }
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn populate_refreshes_disk_after_scoped_incremental_edit() {
        let root = make_temp_dir("scoped-populate");
        let dir = make_temp_dir("scoped-populate-cache");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        let src_file = root.join("src/a.rs");
        let test_file = root.join("tests/b.rs");
        fs::write(&src_file, "fn old() {}").unwrap();
        fs::write(&test_file, "fn stable() {}").unwrap();
        let orig_mtime = fs::metadata(&src_file).unwrap().modified().unwrap();
        let open = || {
            RepoHandle::new(
                canonicalize_best_effort(&root),
                1024 * 1024,
                Arc::new(FileAstCache::new(1024)),
                1,
                None,
            )
        };

        let seed = open();
        seed.full_catalog_sync_with_cache_dir(true, true, &[], &HashMap::new(), Some(&dir));

        let repo = open();
        let src_scope = SearchContentScope::new("src", None).unwrap();
        repo.full_catalog_sync_with_cache_dir(
            true,
            true,
            &[src_scope],
            &HashMap::new(),
            Some(&dir),
        );
        assert!(!repo.read_state().content_loaded);

        fs::write(&src_file, "fn new() {}").unwrap();
        fs::File::options()
            .write(true)
            .open(&src_file)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();
        assert!(!repo.apply_incremental_dirty_paths(
            &[canonicalize_best_effort(&src_file)].into_iter().collect()
        ));
        assert!(
            repo.read_state()
                .disk_snapshot_dirty
                .load(Ordering::Acquire)
        );
        repo.populate_with_cache(&[], Some(&dir));
        assert!(
            !repo
                .read_state()
                .disk_snapshot_dirty
                .load(Ordering::Acquire)
        );

        let cold = open();
        cold.full_catalog_sync_with_cache_dir(false, true, &[], &HashMap::new(), Some(&dir));
        assert_eq!(cold.content_read_count(), 0);
        let state = cold.read_state();
        assert_eq!(
            state.files[state.path_to_idx["src/a.rs"]].text.as_deref(),
            Some("fn new() {}")
        );
        drop(state);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn async_cache_publishes_latest_snapshot_and_releases_generation() {
        let root = make_temp_dir("async");
        let dir = make_temp_dir("async-cache");
        let key = canonicalize_best_effort(&root);
        let file = root.join("entry.rs");
        fs::write(&file, "latest").unwrap();
        let fp = FileFingerprint::from_path(&file).unwrap();
        for text in ["oldest", "middle", "latest"] {
            let entries = vec![DiskCacheWriteEntry {
                stamp: FileChangeStamp::for_path(&file, fp).unwrap_or_default(),
                rel_posix: "entry.rs".to_owned(),
                fingerprint: fp,
                decode_kind: IndexedDecodeKind::Utf8,
                text: Some(Arc::from(text)),
            }];
            save_repo_cache(dir.clone(), &root, entries, false, Arc::default());
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while LATEST_SAVE_GEN.get().unwrap().lock().contains_key(&key) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            load_repo_cache_in(&dir, &key)["entry.rs"].text.as_deref(),
            Some("latest")
        );
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disk_cache_roundtrip_corruption_rejection_and_cold_sync_reuse() {
        let root = make_temp_dir("repo");
        let cache_dir = make_temp_dir("cache");
        let a_path = root.join("alpha.rs");
        let b_path = root.join("beta.rs");
        fs::write(&a_path, "pub fn alpha_cached_fn() -> u32 { 1 }\n").unwrap();
        fs::write(&b_path, "pub fn beta_cached_fn() -> u32 { 2 }\n").unwrap();

        let ast_cache = Arc::new(FileAstCache::new(1024 * 1024));
        let repo1 = RepoHandle::new(
            canonicalize_best_effort(&root),
            8 * 1024 * 1024,
            Arc::clone(&ast_cache),
            1,
            None,
        );
        repo1.full_catalog_sync_with_cache_dir(false, true, &[], &HashMap::new(), Some(&cache_dir));
        assert_eq!(repo1.content_read_count(), 2);

        let catalog = RepoHandle::new(
            canonicalize_best_effort(&root),
            8 * 1024 * 1024,
            Arc::clone(&ast_cache),
            4,
            None,
        );
        catalog.full_catalog_sync_with_cache_dir(
            false,
            false,
            &[],
            &HashMap::new(),
            Some(&cache_dir),
        );
        catalog.populate_with_cache(&[], Some(&cache_dir));
        assert_eq!(catalog.content_read_count(), 0);
        assert!(catalog.read_state().has_full_healthy_content());

        // Second cold repo handle with identical files must skip reading disk files for content.
        let repo2 = RepoHandle::new(
            canonicalize_best_effort(&root),
            8 * 1024 * 1024,
            Arc::clone(&ast_cache),
            2,
            None,
        );
        repo2.full_catalog_sync_with_cache_dir(false, true, &[], &HashMap::new(), Some(&cache_dir));
        assert_eq!(
            repo2.content_read_count(),
            0,
            "cold sync must reuse disk-cached files without re-reading disk"
        );
        {
            let st = repo2.read_state();
            let tri = st.trigrams.as_ref().expect("trigrams rebuilt from cache");
            assert!(matches!(
                tri.query_literal("alpha_cached_fn", true),
                TrigramQueryResult::Candidates(ref v) if v.len() == 1
            ));
        }

        // Mutating one file invalidates only that file while reusing the untouched file.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&b_path, "pub fn beta_modified_fn() -> u32 { 3 }\n").unwrap();
        let repo3 = RepoHandle::new(
            canonicalize_best_effort(&root),
            8 * 1024 * 1024,
            Arc::clone(&ast_cache),
            3,
            None,
        );
        repo3.full_catalog_sync_with_cache_dir(
            false,
            false,
            &[],
            &HashMap::new(),
            Some(&cache_dir),
        );
        repo3.populate_with_cache(&[], Some(&cache_dir));
        assert_eq!(repo3.content_read_count(), 1);
        assert!(
            load_repo_cache_in(&cache_dir, &canonicalize_best_effort(&root))["beta.rs"]
                .text
                .as_ref()
                .unwrap()
                .contains("beta_modified_fn")
        );
        {
            let st = repo3.read_state();
            let tri = st.trigrams.as_ref().expect("trigrams rebuilt");
            assert!(matches!(
                tri.query_literal("beta_modified_fn", true),
                TrigramQueryResult::Candidates(ref v) if v.len() == 1
            ));
        }

        let invalidated = RepoHandle::new(
            canonicalize_best_effort(&root),
            8 * 1024 * 1024,
            Arc::clone(&ast_cache),
            5,
            None,
        );
        invalidated.full_catalog_sync_with_cache_dir(
            false,
            false,
            &[],
            &HashMap::new(),
            Some(&cache_dir),
        );
        let mtime = fs::metadata(&a_path).unwrap().modified().unwrap();
        fs::write(&a_path, "pub fn alpha_edited_fn() -> u32 { 1 }\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&a_path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert!(!invalidated.apply_incremental_dirty_paths(
            &[canonicalize_best_effort(&a_path)].into_iter().collect()
        ));
        invalidated.populate_with_cache(&[], Some(&cache_dir));
        assert_eq!(invalidated.content_read_count(), 1);
        assert!(invalidated.read_state().files.iter().any(|file| {
            file.text
                .as_ref()
                .is_some_and(|text| text.contains("alpha_edited_fn"))
        }));

        // Corrupted checksum must cause clean empty fallback without panicking.
        let cfile = cache_file_path(&cache_dir, &canonicalize_best_effort(&root));
        let mut bytes = fs::read(&cfile).expect("cache exists");
        bytes[10] ^= 0xFF;
        fs::write(&cfile, &bytes).unwrap();
        assert!(load_repo_cache_in(&cache_dir, &canonicalize_best_effort(&root)).is_empty());

        // Partial sync must NOT write a cache file.
        let tiny_cache_dir = make_temp_dir("tiny-cache");
        let tiny_repo = RepoHandle::new(
            canonicalize_best_effort(&root),
            8,
            Arc::clone(&ast_cache),
            4,
            None,
        );
        tiny_repo.full_catalog_sync_with_cache_dir(
            false,
            true,
            &[],
            &HashMap::new(),
            Some(&tiny_cache_dir),
        );
        assert!(tiny_repo.read_state().content_partial);
        assert!(
            !cache_file_path(&tiny_cache_dir, &canonicalize_best_effort(&root)).exists(),
            "partial sync must not persist partial disk cache"
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&cache_dir);
        let _ = fs::remove_dir_all(&tiny_cache_dir);
    }
}
