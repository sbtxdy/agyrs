//! Private persistent workspace catalog cache under `PLUGIN_DATA/index-cache`.
//!
//! Caches `(rel_posix, FileFingerprint, IndexedDecodeKind, Option<Arc<str>>)` outside the
//! repository with SHA-256 trailer verification so cold restarts skip opening unchanged files
//! while rebuilding `TrigramIndex` cleanly on `workspace_sync_pool()`.

use super::ast_cache::FileFingerprint;
use super::repo::IndexedDecodeKind;
use crate::env_flags::read_optional_env_bool;
use crate::paths::{
    canonicalize_best_effort, is_safe_private_storage_dir, resolve_plugin_data_dir, short_path_hash,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fs::{self, OpenOptions};
use std::hash::BuildHasher;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

const MAGIC: &[u8; 8] = b"AGYIC001";
const SHA256_LEN: usize = 32;
/// Maximum size of a single serialized repo cache file (64 MiB).
pub(super) const MAX_REPO_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum total size across all `.v1.bin` cache files under `index-cache` (256 MiB).
const MAX_TOTAL_CACHE_BYTES: usize = 256 * 1024 * 1024;
const STALE_TEMP_AGE: Duration = Duration::from_secs(60);

static NEXT_SAVE_GEN: AtomicU64 = AtomicU64::new(1);
static LATEST_SAVE_GEN: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
static CACHE_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub(super) fn next_save_generation(workspace_root: &Path) -> u64 {
    let save_gen = NEXT_SAVE_GEN.fetch_add(1, Ordering::Relaxed);
    let key = canonicalize_best_effort(workspace_root);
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
        .is_none_or(|&latest| latest == save_gen)
}

#[derive(Debug, Clone)]
pub(super) struct DiskCacheEntry {
    pub(super) fingerprint: FileFingerprint,
    pub(super) decode_kind: IndexedDecodeKind,
    pub(super) text: Option<Arc<str>>,
}

#[derive(Debug, Clone)]
pub(super) struct DiskCacheWriteEntry {
    pub(super) rel_posix: String,
    pub(super) fingerprint: FileFingerprint,
    pub(super) decode_kind: IndexedDecodeKind,
    pub(super) text: Option<Arc<str>>,
}

pub(super) fn is_disk_cache_enabled() -> bool {
    let flag = read_optional_env_bool("AGYRS_INDEX_DISK_CACHE")
        .ok()
        .flatten();
    if cfg!(test) {
        let has_explicit_plugin_data = std::env::var_os("AGYRS_PLUGIN_DATA")
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        return flag == Some(true) && has_explicit_plugin_data;
    }
    flag.unwrap_or(true)
}

pub(super) fn resolve_disk_cache_dir(workspace_root: &Path) -> Option<PathBuf> {
    let data_dir = resolve_plugin_data_dir()?;
    let cache_dir = data_dir.join("index-cache");
    if !is_safe_private_storage_dir(&cache_dir, workspace_root) {
        return None;
    }
    Some(cache_dir)
}

fn cache_file_path(cache_dir: &Path, workspace_root: &Path) -> PathBuf {
    cache_dir.join(format!("{}.v1.bin", short_path_hash(workspace_root)))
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

pub(super) fn deserialize_repo_cache(raw: &[u8]) -> Option<HashMap<String, DiskCacheEntry>> {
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
    let mut map = HashMap::with_capacity(count.min(65_536));
    for _ in 0..count {
        let rel_len = cur.take_u32()? as usize;
        let rel = cur.take_str(rel_len)?.to_string();
        let len = cur.take_u64()?;
        let mtime_ns = cur.take_i128()?;
        let decode_kind = decode_kind_from_byte(cur.take_u8()?)?;
        let has_text = cur.take_u8()?;
        let text = match has_text {
            0 => None,
            1 => {
                let text_len = cur.take_u32()? as usize;
                let s = cur.take_str(text_len)?;
                Some(Arc::<str>::from(s))
            }
            _ => return None,
        };
        map.insert(
            rel,
            DiskCacheEntry {
                fingerprint: FileFingerprint { len, mtime_ns },
                decode_kind,
                text,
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
        let entry_bytes = 4 + ent.rel_posix.len() + 8 + 16 + 1 + 1 + text_bytes;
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
    let path = cache_file_path(cache_dir, workspace_root);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return HashMap::new();
    };
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_REPO_CACHE_BYTES as u64
    {
        return HashMap::new();
    }
    let Ok(raw) = fs::read(&path) else {
        return HashMap::new();
    };
    deserialize_repo_cache(&raw).unwrap_or_default()
}

fn enforce_total_cache_cap(cache_dir: &Path, keep_file: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    let now = SystemTime::now();
    for ent in entries.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with(".tmp-") && name.ends_with(".bin") {
            if let Ok(meta) = fs::symlink_metadata(&p)
                && meta.is_file()
                && !meta.file_type().is_symlink()
                && meta
                    .modified()
                    .ok()
                    .and_then(|m| now.duration_since(m).ok())
                    .is_some_and(|age| age > STALE_TEMP_AGE)
            {
                let _ = fs::remove_file(&p);
            }
            continue;
        }
        if !name.ends_with(".v1.bin") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() {
            continue;
        }
        let len = meta.len();
        total = total.saturating_add(len);
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        files.push((p, len, mtime));
    }
    if total <= MAX_TOTAL_CACHE_BYTES as u64 {
        return;
    }
    files.sort_unstable_by_key(|(_, _, mtime)| *mtime);
    for (path, len, _) in files {
        if total <= MAX_TOTAL_CACHE_BYTES as u64 {
            break;
        }
        if path == keep_file {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

pub(super) fn save_repo_cache_with_gen(
    cache_dir: &Path,
    workspace_root: &Path,
    entries: Vec<DiskCacheWriteEntry>,
    save_gen: u64,
) {
    if !is_safe_private_storage_dir(cache_dir, workspace_root) {
        return;
    }
    let canon_root = canonicalize_best_effort(workspace_root);
    if !is_latest_save_generation(&canon_root, save_gen) {
        return;
    }
    let Some(encoded) = serialize_repo_cache(&entries) else {
        return;
    };
    let _write_guard = CACHE_WRITE_LOCK.get_or_init(|| Mutex::new(())).lock();
    if !is_latest_save_generation(&canon_root, save_gen) {
        return;
    }
    if fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    let Ok(dir_meta) = fs::symlink_metadata(cache_dir) else {
        return;
    };
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return;
    }

    let final_path = cache_file_path(cache_dir, workspace_root);
    let salt = RandomState::new().hash_one((std::process::id(), SystemTime::now()));
    let tmp_path = cache_dir.join(format!(".tmp-{}-{salt:016x}.bin", std::process::id()));
    let write_ok = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(&encoded)?;
        f.flush()?;
        drop(f);
        if !is_latest_save_generation(&canon_root, save_gen) {
            return Err(std::io::Error::other("superseded disk cache generation"));
        }
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    })();
    if write_ok.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    enforce_total_cache_cap(cache_dir, &final_path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::canonicalize_best_effort;
    use crate::workspace::{FileAstCache, RepoHandle, TrigramQueryResult};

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
