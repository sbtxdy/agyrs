//! V3 is a single immutable file. Its manifest has a fixed header, an open-addressed
//! path table and variable-size records. The remaining three sections store text,
//! delta-coded trigrams and symbol bundles. Each record authenticates its own spans,
//! so a scoped lookup touches only the requested records and bounded collision chains.

use super::{
    CacheDir, Cursor, DiskCacheEntry, DiskCacheWriteEntry, MAX_REPO_CACHE_BYTES,
    decode_kind_from_byte, encode_decode_kind,
};
use crate::AstAnalyzer;
use crate::encoding::normalize_crlf_cow;
use crate::paths::{
    canonicalize_best_effort, is_safe_private_storage_dir, is_windows_unc_path,
    resolve_plugin_data_dir, strip_windows_verbatim, to_posix_path,
};
use crate::rev::{sha256_bytes, sha256_hex};
use crate::workspace::repo::{MAX_INDEXED_FILE_BYTES, MAX_INDEXED_FILES};
use crate::workspace::trigram::{MAX_TRIGRAMS_PER_FILE, extract_unique_trigrams};
use crate::workspace::{FileAstCache, FileChangeStamp, FileFingerprint, IndexedDecodeKind};
use agyrs_win32::win32::ReadOnlySnapshot;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAGIC: &[u8; 8] = b"AGYIC003";
const HEADER: usize = 8 + 32 + 4 + 4 * 4 + 32;
const PROBE_LIMIT: usize = 64;
const MAX_SYMBOL_INPUT: usize = 256 * 1024;
const MAX_SYMBOL_RECORD: usize = 1024 * 1024;
const SYMBOL_BUDGET: usize = 8 * 1024 * 1024;

pub(super) struct Context {
    key: [u8; 32],
    parser: Arc<dyn AstAnalyzer>,
}

pub(super) fn directory(root: &Path, parser: Arc<dyn AstAnalyzer>) -> Option<CacheDir> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let private = resolve_plugin_data_dir()?;
    location(&local, &private, root, parser)
}

fn location(
    local: &Path,
    private: &Path,
    root: &Path,
    parser: Arc<dyn AstAnalyzer>,
) -> Option<CacheDir> {
    if !local.is_absolute() || is_windows_unc_path(local.to_str()?) {
        return None;
    }
    let base = strip_windows_verbatim(std::fs::canonicalize(local).ok()?);
    let canonical = strip_windows_verbatim(std::fs::canonicalize(root).ok()?);
    let path = base.join("agyrs-shared").join("index-cache");
    if is_windows_unc_path(base.to_str()?)
        || is_windows_unc_path(canonical.to_str()?)
        || !is_safe_private_storage_dir(&path, root)
        || !is_safe_private_storage_dir(root, &path)
        || !is_safe_private_storage_dir(&path, private)
        || !is_safe_private_storage_dir(private, &path)
        || strip_windows_verbatim(canonicalize_best_effort(&path)) != path
    {
        return None;
    }
    let normalized = to_posix_path(canonical.to_str()?).to_ascii_lowercase();
    let abi = parser.snapshot_abi()?;
    let key = sha256_bytes(format!("agyrs/v3\0{abi}\0{normalized}").as_bytes());
    Some(CacheDir {
        path,
        shared: Some(Box::new(Context { key, parser })),
    })
}

fn record_hash(key: &[u8; 32], metadata: &[u8], sections: [&[u8]; 3]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(key);
    hash.update(metadata);
    for section in sections {
        hash.update(section);
    }
    hash.finalize().into()
}

fn slots(count: usize) -> usize {
    (count * 2).next_power_of_two()
}

fn probes(path: &str, capacity: usize) -> impl Iterator<Item = usize> {
    let hash = sha256_bytes(path.as_bytes());
    let start = u32::from_le_bytes([hash[0], hash[1], hash[2], hash[3]]) as usize;
    (0..PROBE_LIMIT.min(capacity))
        .map(move |step| HEADER + 4 * (start.wrapping_add(step) & (capacity - 1)))
}

fn append_u32(out: &mut Vec<u8>, value: usize) {
    // Every offset is bounded by the 64 MiB snapshot ceiling.
    out.extend_from_slice(&(value as u32).to_le_bytes());
}

fn encode_trigrams(text: &str, out: &mut Vec<u8>) {
    let Some(mut unique) = extract_unique_trigrams(text.as_bytes()) else {
        // Overflow and special case folds must always be included in searches.
        out.push(0);
        return;
    };
    out.push(1);
    unique.sort_unstable();
    let mut last = 0;
    for value in unique {
        let mut delta = value - last;
        last = value;
        while delta >= 0x80 {
            out.push((delta as u8) | 0x80);
            delta >>= 7;
        }
        out.push(delta as u8);
    }
}

fn decode_trigrams(bytes: &[u8]) -> Option<Vec<u32>> {
    let payload = bytes.strip_prefix(&[1])?;
    let mut values = Vec::with_capacity(payload.len().min(MAX_TRIGRAMS_PER_FILE));
    let mut prev = 0u32;
    let mut shift = 0;
    let mut delta = 0;
    for &byte in payload {
        if shift > 21 || values.len() >= MAX_TRIGRAMS_PER_FILE {
            return None;
        }
        delta |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 != 0 {
            shift += 7;
            continue;
        }
        if delta == 0 && !values.is_empty() {
            return None;
        }
        prev = prev.checked_add(delta)?;
        if prev > 0x00ff_ffff {
            return None;
        }
        values.push(prev);
        delta = 0;
        shift = 0;
    }
    (shift == 0).then_some(values)
}

impl Context {
    pub(super) fn file_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.v3.bin", &sha256_hex(&self.key)[..16]))
    }

    fn append_symbols(&self, path: &Path, text: &str, out: &mut Vec<u8>) {
        if text.len() > MAX_SYMBOL_INPUT
            || out.len() >= SYMBOL_BUDGET
            || !self.parser.is_supported_path(path)
        {
            return;
        }
        let source = normalize_crlf_cow(text);
        let symbols = self.parser.extract_symbols_from_str(path, &source);
        if let Ok(bytes) = serde_json::to_vec(&symbols)
            && bytes.len() <= MAX_SYMBOL_RECORD.min(SYMBOL_BUDGET - out.len())
        {
            out.extend_from_slice(&bytes);
        }
    }

    pub(super) fn serialize(
        &self,
        dir: &Path,
        root: &Path,
        entries: &[DiskCacheWriteEntry],
    ) -> Option<Vec<u8>> {
        let count = entries
            .iter()
            .filter(|entry| encode_decode_kind(entry.decode_kind).is_some())
            .count();
        if count > MAX_INDEXED_FILES {
            return None;
        }
        let previous = ReadOnlySnapshot::open(&self.file_path(dir), MAX_REPO_CACHE_BYTES)
            .ok()
            .map(Arc::new);
        let view = previous
            .as_ref()
            .and_then(|file| View::open(file, &self.key));
        let capacity = slots(count);
        let mut manifest = vec![0; HEADER + capacity * 4];
        let mut sections: [Vec<u8>; 3] = Default::default();
        for entry in entries {
            let Some(kind) = encode_decode_kind(entry.decode_kind) else {
                // A transient read failure must not discard unrelated files.
                continue;
            };
            let name = &entry.rel_posix;
            let slot = probes(name, capacity).find(|&at| manifest[at..at + 4] == [0; 4])?;
            let start = manifest.len();
            manifest[slot..slot + 4].copy_from_slice(&(start as u32).to_le_bytes());
            append_u32(&mut manifest, name.len());
            manifest.extend_from_slice(name.as_bytes());
            manifest.extend_from_slice(&entry.fingerprint.len.to_le_bytes());
            manifest.extend_from_slice(&entry.fingerprint.mtime_ns.to_le_bytes());
            for part in entry.stamp.0 {
                manifest.extend_from_slice(&part.to_le_bytes());
            }
            manifest.push(kind);
            let starts = sections.each_ref().map(Vec::len);
            if let Some(text) = &entry.text {
                sections[0].extend_from_slice(text.as_bytes());
                if let Some((trigrams, symbols)) =
                    view.as_ref().and_then(|v| v.reusable(name, text))
                {
                    sections[1].extend_from_slice(trigrams);
                    if symbols.len() <= SYMBOL_BUDGET - sections[2].len() {
                        sections[2].extend_from_slice(symbols);
                    }
                } else {
                    encode_trigrams(text, &mut sections[1]);
                    self.append_symbols(&root.join(name), text, &mut sections[2]);
                }
            }
            if manifest.len() + 24 + 32 + sections.iter().map(Vec::len).sum::<usize>()
                > MAX_REPO_CACHE_BYTES
            {
                return None;
            }
            for (section, begin) in sections.iter().zip(starts) {
                append_u32(&mut manifest, begin);
                append_u32(&mut manifest, section.len());
            }
            let slices = std::array::from_fn(|i| &sections[i][starts[i]..]);
            let hash = record_hash(&self.key, &manifest[start..], slices);
            manifest.extend_from_slice(&hash);
        }
        let mut header = Vec::with_capacity(HEADER);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&self.key);
        append_u32(&mut header, count);
        let mut end = manifest.len();
        append_u32(&mut header, end);
        for section in &sections {
            end += section.len();
            append_u32(&mut header, end);
        }
        header.extend_from_slice(&sha256_bytes(&header));
        manifest[..HEADER].copy_from_slice(&header);
        manifest.reserve_exact(end - manifest.len());
        for section in sections {
            manifest.extend_from_slice(&section);
        }
        Some(manifest)
    }

    pub(super) fn load(
        &self,
        dir: &Path,
        wanted: Option<&HashSet<&str>>,
        budget: usize,
    ) -> HashMap<String, DiskCacheEntry> {
        let Ok(file) = ReadOnlySnapshot::open(&self.file_path(dir), MAX_REPO_CACHE_BYTES) else {
            return HashMap::new();
        };
        let file = Arc::new(file);
        let Some(view) = View::open(&file, &self.key) else {
            return HashMap::new();
        };
        view.collect(wanted, budget).unwrap_or_default()
    }
}

struct CheckedRecord {
    fingerprint: FileFingerprint,
    stamp: FileChangeStamp,
    decode_kind: IndexedDecodeKind,
    spans: [Range<usize>; 3],
}
struct View<'a> {
    file: &'a Arc<ReadOnlySnapshot>,
    key: &'a [u8; 32],
    count: usize,
    bounds: [usize; 4],
}

impl<'a> View<'a> {
    fn open(file: &'a Arc<ReadOnlySnapshot>, key: &'a [u8; 32]) -> Option<Self> {
        let bytes = file.as_bytes();
        let mut cur = Cursor { bytes, pos: 0 };
        if cur.take(8)? != MAGIC || cur.take(32)? != key {
            return None;
        }
        let count = cur.take_u32()? as usize;
        let mut bounds = [0; 4];
        for end in &mut bounds {
            *end = cur.take_u32()? as usize;
        }
        if count > MAX_INDEXED_FILES
            || bounds[0] < HEADER + slots(count) * 4
            || !bounds.is_sorted()
            || bounds[3] != bytes.len()
            || cur.take(32)? != sha256_bytes(&bytes[..HEADER - 32])
        {
            return None;
        }
        Some(Self {
            file,
            key,
            count,
            bounds,
        })
    }

    fn slot(&self, at: usize) -> Option<usize> {
        let bytes = self.file.as_bytes().get(at..at + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize)
    }

    fn record(&self, start: usize) -> Option<(&'a str, Cursor<'a>)> {
        if start < HEADER + slots(self.count) * 4 {
            return None;
        }
        let mut cur = Cursor {
            bytes: &self.file.as_bytes()[..self.bounds[0]],
            pos: start,
        };
        let len = cur.take_u32()? as usize;
        Some((cur.take_str(len)?, cur))
    }

    fn lookup(&self, name: &str) -> Option<usize> {
        for at in probes(name, slots(self.count)) {
            let start = self.slot(at)?;
            if self.record(start)?.0 == name {
                return Some(start);
            }
        }
        None
    }

    fn checked_record(&self, start: usize, mut cur: Cursor<'a>) -> Option<CheckedRecord> {
        let fingerprint = FileFingerprint {
            len: cur.take_u64()?,
            mtime_ns: cur.take_i128()?,
        };
        let stamp = FileChangeStamp([cur.take_u64()?, cur.take_u64()?, cur.take_u64()?]);
        let decode_kind = decode_kind_from_byte(cur.take_u8()?)?;
        let mut spans = [0..0, 0..0, 0..0];
        for (i, span) in spans.iter_mut().enumerate() {
            let base = self.bounds[i];
            let left = base.checked_add(cur.take_u32()? as usize)?;
            let right = base.checked_add(cur.take_u32()? as usize)?;
            if left > right || right > self.bounds[i + 1] {
                return None;
            }
            *span = left..right;
        }
        let bytes = self.file.as_bytes();
        let parts = std::array::from_fn(|i| &bytes[spans[i].clone()]);
        let metadata = &bytes[start..cur.pos];
        if parts[0].len() > 3 * MAX_INDEXED_FILE_BYTES as usize
            || parts[1].len() > 4 * MAX_TRIGRAMS_PER_FILE + 1
            || parts[2].len() > MAX_SYMBOL_RECORD
            || cur.take(32)? != record_hash(self.key, metadata, parts)
        {
            return None;
        }
        Some(CheckedRecord {
            fingerprint,
            stamp,
            decode_kind,
            spans,
        })
    }

    // Verify both the previous record and its exact source bytes. A changed file
    // may retain its timestamp and length, and a damaged record must be rebuilt.
    fn reusable(&self, name: &str, text: &str) -> Option<(&'a [u8], &'a [u8])> {
        let start = self.lookup(name)?;
        let (_, cur) = self.record(start)?;
        let [content, trigrams, symbols] = self.checked_record(start, cur)?.spans;
        let bytes = self.file.as_bytes();
        if trigrams.is_empty() || &bytes[content] != text.as_bytes() {
            return None;
        }
        Some((&bytes[trigrams], &bytes[symbols]))
    }

    fn entry(&self, start: usize, cur: Cursor<'a>, budget: &mut usize) -> Option<DiskCacheEntry> {
        let CheckedRecord {
            fingerprint,
            stamp,
            decode_kind,
            spans: [content, trigrams, symbols],
        } = self.checked_record(start, cur)?;
        *budget = budget.checked_sub(content.len())?;
        let has_text = !matches!(
            decode_kind,
            IndexedDecodeKind::Binary | IndexedDecodeKind::TooLarge
        );
        let (text, derived) = if has_text {
            let content = Arc::from(std::str::from_utf8(&self.file.as_bytes()[content]).ok()?);
            // Defer expansion until a live handle confirms this entry. Large catalogs
            // retain only the mapped compressed data outside the current load batch.
            let derived = Derived {
                file: Arc::clone(self.file),
                trigrams,
                symbols,
            };
            (Some(content), Some(derived))
        } else {
            (None, None)
        };
        Some(DiskCacheEntry {
            fingerprint,
            stamp,
            decode_kind,
            text,
            derived,
        })
    }

    fn collect(
        &self,
        wanted: Option<&HashSet<&str>>,
        mut budget: usize,
    ) -> Option<HashMap<String, DiskCacheEntry>> {
        let mut map =
            HashMap::with_capacity(wanted.map_or(self.count, |w| w.len().min(self.count)));
        let mut add = |start| {
            let (name, cur) = self.record(start)?;
            let entry = self.entry(start, cur, &mut budget)?;
            map.insert(name.to_owned(), entry).is_none().then_some(())
        };
        if let Some(paths) = wanted {
            for name in paths {
                if let Some(start) = self.lookup(name) {
                    add(start)?;
                }
            }
        } else {
            for i in 0..slots(self.count) {
                let start = self.slot(HEADER + i * 4)?;
                if start != 0 {
                    add(start)?;
                }
            }
            if map.len() != self.count {
                return None;
            }
        }
        Some(map)
    }
}

pub(in crate::workspace) struct Derived {
    file: Arc<ReadOnlySnapshot>,
    trigrams: Range<usize>,
    symbols: Range<usize>,
}

impl Derived {
    pub(in crate::workspace) fn restore(
        self,
        cache: &FileAstCache,
        path: &Path,
        text: &Arc<str>,
        fingerprint: FileFingerprint,
        read: (u64, FileChangeStamp),
    ) -> Option<Vec<u32>> {
        let bytes = self.file.as_bytes();
        if !self.symbols.is_empty() {
            cache.put_snapshot_outline(
                path,
                fingerprint,
                Arc::clone(text),
                &bytes[self.symbols],
                read,
            );
        }
        decode_trigrams(&bytes[self.trigrams])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OutlineSymbol;
    use crate::workspace::disk_cache::save_repo_cache;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Parser(&'static str, AtomicUsize);

    impl AstAnalyzer for Parser {
        fn snapshot_abi(&self) -> Option<&'static str> {
            Some(self.0)
        }
        fn is_supported_path(&self, _: &Path) -> bool {
            true
        }
        fn extract_symbols(&self, _: &Path, _: &[&str]) -> Vec<OutlineSymbol> {
            self.1.fetch_add(1, Ordering::Relaxed);
            vec![OutlineSymbol {
                name: "example".into(),
                kind: "fn".into(),
                start_line: 1,
                end_line: 1,
                decl_line: 1,
                name_position: Some((1, 3)),
                exported: true,
                inline_test: false,
                detail: None,
                fields: vec![],
                children: vec![],
            }]
        }
    }

    fn write_entry(root: &Path, name: &str, text: &str) -> DiskCacheWriteEntry {
        let path = root.join(name);
        fs::write(&path, text).unwrap();
        let (fingerprint, stamp) = FileChangeStamp::probe_regular_file(&path).unwrap();
        DiskCacheWriteEntry {
            rel_posix: name.into(),
            fingerprint,
            stamp,
            decode_kind: IndexedDecodeKind::Utf8,
            text: Some(text.into()),
        }
    }

    #[test]
    fn long_local_paths_keep_shared_generations_outside_private_storage() {
        let base = std::env::temp_dir().join(format!(
            "agyrs-v3-long-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let root = base.join("repo");
        let local = base.join("x".repeat(100)).join("y".repeat(100));
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&root).unwrap();
        let parser = || Arc::new(Parser("test/long", AtomicUsize::new(0))) as Arc<dyn AstAnalyzer>;
        let host = base.join("host");
        let writer = location(&local, &host, &root, parser()).expect("long local directory");
        let dirty = Arc::new(AtomicBool::new(true));
        save_repo_cache(
            writer,
            &root,
            vec![write_entry(&root, "lib.rs", "fn example() {}")],
            true,
            Arc::clone(&dirty),
        );
        assert!(!dirty.load(Ordering::Acquire));
        let reader = location(&local, &host, &root, parser()).expect("existing long directory");
        assert_eq!(reader.load(&root).len(), 1);
        assert!(location(&local, &reader.path, &root, parser()).is_none());
        assert!(location(&local, &host, &local, parser()).is_none());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn immutable_shared_generation_is_scoped_and_parser_specific() {
        let base = std::env::temp_dir().join(format!(
            "agyrs-v3-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let root = base.join("repo");
        fs::create_dir_all(&root).unwrap();
        let parser = || Arc::new(Parser("test/1", AtomicUsize::new(0))) as Arc<dyn AstAnalyzer>;
        let location_for = |host: &str| location(&base, &base.join(host), &root, parser()).unwrap();
        let writer = location_for("host-a");
        let reader = location_for("host-b");
        let ctx = reader.shared.as_ref().unwrap();
        let file = ctx.file_path(&reader.path);
        let entries = vec![
            write_entry(&root, "a.rs", "fn example() {}\r\n"),
            write_entry(&root, "b.rs", "fn other() {}\n"),
        ];
        let dirty = Arc::new(AtomicBool::new(true));
        save_repo_cache(writer, &root, entries, true, Arc::clone(&dirty));
        assert!(!dirty.load(Ordering::Acquire));
        assert_eq!(reader.load(&root).len(), 2);
        let wanted = HashSet::from(["a.rs"]);
        let mut hits = ctx.load(&reader.path, Some(&wanted), 200);
        assert_eq!(hits.len(), 1);
        let hit = hits.remove("a.rs").unwrap();
        let cache = FileAstCache::new(1024 * 1024);
        let path = root.join("a.rs");
        let text = hit.text.unwrap();
        assert_eq!(&*text, "fn example() {}\r\n");
        let actual = hit.derived.unwrap().restore(
            &cache,
            &path,
            &text,
            hit.fingerprint,
            (cache.read_token(), hit.stamp),
        );
        let mut expected = extract_unique_trigrams(text.as_bytes()).unwrap();
        expected.sort_unstable();
        assert_eq!(actual, Some(expected));
        // A valid symbol result alone cannot distinguish restoration from reparsing.
        let reader_parser = Parser("test/1", AtomicUsize::new(0));
        cache.get_or_compute_catalog_symbol_index(
            &path,
            hit.fingerprint,
            &normalize_crlf_cow(&text),
            &reader_parser,
            (cache.read_token(), hit.stamp),
            |source_rev, symbols| {
                assert_eq!(symbols[0].name, "example");
                Arc::new(crate::workspace::SymbolSearchIndex {
                    relative_path: "a.rs".into(),
                    source_rev,
                    path_words: "a rs".into(),
                    rows: Box::new([]),
                })
            },
        );
        assert_eq!(reader_parser.1.load(Ordering::Relaxed), 0);
        let outline = cache.get_outline(&path, hit.fingerprint).unwrap();
        assert_eq!(outline.symbols[0].name, "example");
        assert!(ctx.load(&reader.path, Some(&wanted), 3).is_empty());
        let different = location(
            &base,
            &base.join("host-a"),
            &root,
            Arc::new(Parser("test/2", AtomicUsize::new(0))),
        )
        .unwrap();
        assert!(different.load(&root).is_empty());
        assert!(location(&base, &base, &root, parser()).is_none());
        assert!(location(&root, &base.join("host-a"), &root, parser()).is_none());

        let original = fs::read(&file).unwrap();
        let mut damaged = original.clone();
        // Only the second symbol bundle is corrupt. Scoped reads must not scan it.
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&file, &damaged).unwrap();
        assert!(reader.load(&root).is_empty());
        assert_eq!(ctx.load(&reader.path, Some(&wanted), 200).len(), 1);
        for offset in [0, 40, 44, 48, 52] {
            let mut damaged = original.clone();
            let at = if offset < 44 {
                offset
            } else {
                u32::from_le_bytes(original[offset..offset + 4].try_into().unwrap()) as usize
            };
            damaged[at] ^= 0x80;
            fs::write(&file, &damaged).unwrap();
            assert!(ctx.load(&reader.path, Some(&wanted), 200).is_empty());
        }
        fs::write(&file, &original[..HEADER - 1]).unwrap();
        assert!(reader.load(&root).is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn republish_skips_unreadable_files_and_recomputes_only_changed_or_corrupt_records() {
        let base = std::env::temp_dir().join(format!(
            "agyrs-v3-refresh-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let root = base.join("repo");
        fs::create_dir_all(&root).unwrap();
        let parser = Arc::new(Parser("test/1", AtomicUsize::new(0)));
        let cache = || {
            location(
                &base,
                &base.join("private"),
                &root,
                Arc::<Parser>::clone(&parser),
            )
            .unwrap()
        };
        let publish = |entries: &[DiskCacheWriteEntry]| {
            let dirty = Arc::new(AtomicBool::new(true));
            save_repo_cache(cache(), &root, entries.to_vec(), true, Arc::clone(&dirty));
            assert!(!dirty.load(Ordering::Acquire));
        };
        let mut entries = [
            write_entry(&root, "a.rs", "fn alpha() {}"),
            write_entry(&root, "b.rs", "fn bravo() {}"),
            write_entry(&root, "locked.rs", "fn locked() {}"),
        ];
        entries[2].decode_kind = IndexedDecodeKind::Unreadable;
        entries[2].text = None;
        publish(&entries);
        let reader = cache();
        let file = reader.shared.as_ref().unwrap().file_path(&reader.path);
        let initial = reader.load(&root);
        assert_eq!(initial.len(), 2);
        assert!(!initial.contains_key("locked.rs"));
        assert_eq!(parser.1.load(Ordering::Relaxed), 2);

        // Keep the same metadata to exercise the byte-for-byte reuse check.
        entries[0].text = Some("fn delta() {}".into());
        publish(&entries);
        assert_eq!(parser.1.load(Ordering::Relaxed), 3);
        assert_eq!(
            reader.load(&root)["a.rs"].text.as_deref(),
            Some("fn delta() {}")
        );
        let original = fs::read(&file).unwrap();
        let mut damaged = original.clone();
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&file, &damaged).unwrap();
        publish(&entries);
        assert_eq!(parser.1.load(Ordering::Relaxed), 4);
        assert_eq!(fs::read(&file).unwrap(), original);
        drop(initial);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn compressed_postings_keep_case_fold_overflow_and_empty_files_distinct() {
        for text in ["", "a", "AaBbCc", "ſpecial", "Kelvin", "数字🔎", "\0\0\0"] {
            let mut encoded = vec![];
            encode_trigrams(text, &mut encoded);
            let mut expected = extract_unique_trigrams(text.as_bytes());
            if let Some(items) = &mut expected {
                items.sort_unstable();
            }
            assert_eq!(decode_trigrams(&encoded), expected);
        }
        assert!(decode_trigrams(&[1, 0x80]).is_none());
        assert!(decode_trigrams(&[1, 2, 0]).is_none());
        assert!(decode_trigrams(&[1, 255, 255, 255, 255, 1]).is_none());
    }
}
