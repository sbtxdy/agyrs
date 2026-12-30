//! Fingerprint-verified, memory-bounded per-file AST and outline cache.
//!
//! Caches parsed symbols, noise spans, and imports across `quick_outline`,
//! `batch_search`, `dep_graph`, `diff_impact`, `refs`, and `pack`
//! without violating L0 Tree-sitter isolation: callers pass `&dyn AstAnalyzer` on cache misses.

mod source;
use source::BundleInput;
pub use source::SourceSnapshot;

use super::{FileChangeStamp, read_stamped_text_auto_gb};
use crate::encoding::normalize_crlf_cow;
use crate::rev::content_rev;
use crate::{AstAnalyzer, AstBundleRequest, ImportedModule, NoiseSpan, OutlineSymbol};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::Metadata;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;

/// Compact file state fingerprint (`len`, `mtime_ns`) used for O(1) cache verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileFingerprint {
    pub len: u64,
    pub mtime_ns: i128,
}

impl FileFingerprint {
    /// Sentinel fingerprint guaranteed never to match real filesystem metadata
    /// (used to force a re-read after a transient unreadable file lock error).
    pub(super) const INVALID: Self = Self {
        len: u64::MAX,
        mtime_ns: i128::MIN,
    };

    pub fn from_metadata(meta: &Metadata) -> Self {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(0);
        Self {
            len: meta.len(),
            mtime_ns,
        }
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        std::fs::metadata(path)
            .ok()
            .map(|m| Self::from_metadata(&m))
    }
}

/// Shared Arc-wrapped bundle returned from `FileAstCache`.
#[derive(Debug, Clone, Default)]
pub struct CachedAstBundle {
    pub symbols: Option<Arc<[OutlineSymbol]>>,
    pub noise_spans: Option<Arc<[NoiseSpan]>>,
    pub imports: Option<Arc<[ImportedModule]>>,
}

/// Cached `quick_outline` file payload (auto-decoded UTF-8 text + extracted symbols).
#[derive(Debug, Clone)]
pub struct CachedOutlineEntry {
    pub source_text: Arc<str>,
    pub symbols: Arc<[OutlineSymbol]>,
}

pub struct SymbolSearchRow {
    pub name: String,
    pub owner: Option<String>,
    pub qualified_name: String,
    pub bare_name: String,
    pub exported: bool,
    pub inline_test: bool,
    pub kind: String,
    pub line: usize,
    pub words: String,
    pub doc_words: String,
}

pub struct SymbolSearchIndex {
    pub relative_path: String,
    pub source_rev: String,
    pub path_words: String,
    pub rows: Box<[SymbolSearchRow]>,
}

impl SymbolSearchIndex {
    fn approx_bytes(&self) -> usize {
        let row_bytes: usize = self
            .rows
            .iter()
            .map(|row| {
                size_of::<SymbolSearchRow>()
                    + row.name.capacity()
                    + row.owner.as_ref().map_or(0, String::capacity)
                    + row.qualified_name.capacity()
                    + row.bare_name.capacity()
                    + row.kind.capacity()
                    + row.words.capacity()
                    + row.doc_words.capacity()
            })
            .sum();
        size_of::<Self>()
            + self.relative_path.capacity()
            + self.source_rev.capacity()
            + self.path_words.capacity()
            + row_bytes
    }
}

#[derive(Clone, PartialEq, Eq)]
struct AstVersion {
    fingerprint: FileFingerprint,
    source_rev: String,
    stamp: FileChangeStamp,
}

impl AstVersion {
    // Callers with only a fingerprint may have read their source before this cache was
    // consulted. Re-bind it to the live file instead of trusting a post-read stat.
    fn verify(&mut self, path: &Path) -> bool {
        if self.stamp == FileChangeStamp::default() {
            let Some((text, fingerprint, stamp)) =
                read_stamped_text_auto_gb(path, self.fingerprint.len)
            else {
                return false;
            };
            if fingerprint != self.fingerprint
                || content_rev(&normalize_crlf_cow(&text)) != self.source_rev
            {
                return false;
            }
            self.stamp = stamp;
        }
        self.stamp == FileChangeStamp::default()
            || FileChangeStamp::for_path(path, self.fingerprint) == Some(self.stamp)
    }
}

struct AstCacheEntry {
    version: AstVersion,
    published_at: u64,
    source_text: Option<Arc<str>>,
    symbols: Option<Arc<[OutlineSymbol]>>,
    encoded_symbols: Option<Arc<[u8]>>,
    search_index: Option<Arc<SymbolSearchIndex>>,
    noise_spans: Option<Arc<[NoiseSpan]>>,
    imports: Option<Arc<[ImportedModule]>>,
    approx_bytes: usize,
    last_used: u64,
}

impl AstCacheEntry {
    fn outline(&self) -> Option<CachedOutlineEntry> {
        Some(CachedOutlineEntry {
            source_text: Arc::clone(self.source_text.as_ref()?),
            symbols: Arc::clone(self.symbols.as_ref()?),
        })
    }
}

const AST_CACHE_SHARDS: usize = 16;

struct AstCacheShard {
    entries: HashMap<PathBuf, AstCacheEntry>,
    invalidated_at: u64,
}

/// Thread-safe, sharded, LRU-evicting per-file AST cache shared across all MCP tools.
pub struct FileAstCache {
    pub(super) snapshot_parser: OnceLock<Arc<dyn AstAnalyzer>>,
    max_bytes: usize,
    shards: [Mutex<AstCacheShard>; AST_CACHE_SHARDS],
    total_bytes: AtomicUsize,
    clock: AtomicU64,
    evict_lock: Mutex<()>,
}

impl FileAstCache {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            snapshot_parser: OnceLock::new(),
            max_bytes,
            shards: std::array::from_fn(|_| {
                Mutex::new(AstCacheShard {
                    entries: HashMap::new(),
                    invalidated_at: 0,
                })
            }),
            total_bytes: AtomicUsize::new(0),
            clock: AtomicU64::new(0),
            evict_lock: Mutex::new(()),
        }
    }

    #[inline]
    fn next_clock(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    /// Capture before opening a file or taking a repository snapshot. Only invalidations
    /// of the destination shard supersede this token, including invalidations on a miss.
    pub fn read_token(&self) -> u64 {
        self.next_clock()
    }

    #[inline]
    fn shard_for_key(&self, key: &Path) -> &Mutex<AstCacheShard> {
        &self.shards[shard_index_for_key(key)]
    }

    #[inline]
    fn adjust_total_bytes(&self, old_bytes: usize, new_bytes: usize) {
        if new_bytes >= old_bytes {
            self.total_bytes
                .fetch_add(new_bytes - old_bytes, Ordering::Relaxed);
        } else {
            let delta = old_bytes - new_bytes;
            let mut cur = self.total_bytes.load(Ordering::Relaxed);
            while let Err(next) = self.total_bytes.compare_exchange_weak(
                cur,
                cur.saturating_sub(delta),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                cur = next;
            }
        }
    }

    // V3 stores symbol bundles separately from source text. A text-only search
    // never needs to build thousands of OutlineSymbol trees. Decode outside the
    // shard lock, then promote only the exact bytes we observed before unlocking.
    fn shard_for_read(
        &self,
        key: &Path,
        symbols: bool,
    ) -> parking_lot::MutexGuard<'_, AstCacheShard> {
        let shard = self.shard_for_key(key);
        let mut guard = shard.lock();
        if !symbols {
            return guard;
        }
        let Some(bytes) = guard
            .entries
            .get(key)
            .and_then(|e| e.encoded_symbols.clone())
        else {
            return guard;
        };
        drop(guard);
        let decoded = serde_json::from_slice::<Vec<OutlineSymbol>>(&bytes).ok();
        guard = shard.lock();
        if let Some(entry) = guard.entries.get_mut(key)
            && entry
                .encoded_symbols
                .as_ref()
                .is_some_and(|b| Arc::ptr_eq(b, &bytes))
        {
            entry.encoded_symbols = None;
            entry.symbols = decoded.map(Arc::from);
            entry.last_used = self.next_clock();
            let new_bytes = estimate_entry_bytes(entry);
            self.adjust_total_bytes(entry.approx_bytes, new_bytes);
            entry.approx_bytes = new_bytes;
            if self.approx_bytes() > self.max_bytes {
                drop(guard);
                self.evict_if_over_cap();
                return shard.lock();
            }
        }
        guard
    }
    fn lookup_bundle_by_key(
        &self,
        cache_key: &Path,
        fingerprint: FileFingerprint,
        source_rev: Option<&str>,
        want: AstBundleRequest,
    ) -> (CachedAstBundle, AstBundleRequest, bool) {
        let mut missing = AstBundleRequest::default();
        let mut cached = CachedAstBundle::default();
        let now = self.next_clock();
        let mut guard = self.shard_for_read(cache_key, want.symbols);
        if let Some(entry) = guard.entries.get_mut(cache_key)
            && entry.version.fingerprint == fingerprint
            && source_rev.is_none_or(|rev| entry.version.source_rev == rev)
        {
            entry.last_used = now;
            if want.symbols {
                if let Some(ref s) = entry.symbols {
                    cached.symbols = Some(Arc::clone(s));
                } else {
                    missing.symbols = true;
                }
            }
            if want.noise_spans {
                if let Some(ref n) = entry.noise_spans {
                    cached.noise_spans = Some(Arc::clone(n));
                } else {
                    missing.noise_spans = true;
                }
            }
            if want.imports {
                if let Some(ref i) = entry.imports {
                    cached.imports = Some(Arc::clone(i));
                } else {
                    missing.imports = true;
                }
            }
            (cached, missing, true)
        } else {
            (cached, want, false)
        }
    }

    fn publish(
        &self,
        cache_key: PathBuf,
        token: u64,
        mut version: AstVersion,
        expected_stamp: Option<FileChangeStamp>,
        update: impl FnOnce(&mut AstCacheEntry),
    ) {
        // Keep I/O and parsing out of the shard lock. Recheck invalidation and any
        // competing publication while holding the same lock as the mutation.
        if !version.verify(&cache_key) {
            return;
        }
        // Re-reading the same LF text must not rebind a known file identity.
        if expected_stamp.is_some_and(|stamp| version.stamp != stamp) {
            return;
        }
        {
            let mut guard = self.shard_for_key(&cache_key).lock();
            if guard.invalidated_at > token {
                return;
            }
            let now = self.next_clock();
            let new_entry = |version| AstCacheEntry {
                version,
                published_at: now,
                source_text: None,
                symbols: None,
                encoded_symbols: None,
                search_index: None,
                noise_spans: None,
                imports: None,
                approx_bytes: 0,
                last_used: now,
            };
            let old_bytes = guard.entries.get(&cache_key).map_or(0, |e| e.approx_bytes);
            let entry = match guard.entries.entry(cache_key) {
                std::collections::hash_map::Entry::Vacant(slot) => slot.insert(new_entry(version)),
                std::collections::hash_map::Entry::Occupied(slot) => {
                    let entry = slot.into_mut();
                    if entry.version != version {
                        if entry.published_at > token {
                            return;
                        }
                        *entry = new_entry(version);
                    }
                    entry
                }
            };
            entry.last_used = now;
            update(entry);
            if entry.symbols.is_some() {
                entry.encoded_symbols = None;
            }
            let new_bytes = estimate_entry_bytes(entry);
            entry.approx_bytes = new_bytes;
            self.adjust_total_bytes(old_bytes, new_bytes);
        }
        self.evict_if_over_cap();
    }

    /// Returns requested AST slices for `(abs_path, fingerprint)`, computing ONLY missing
    /// fields in a single lock-free `analyze_bundle` pass when needed.
    ///
    /// Probes the lexical normalized key first (zero syscalls on warm hits), falling back to
    /// canonicalization only on misses to preserve symlink / short-path aliasing semantics.
    pub fn get_or_compute_bundle(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        normalized_source: &str,
        analyzer: &dyn AstAnalyzer,
        want: AstBundleRequest,
    ) -> CachedAstBundle {
        self.get_or_compute_bundle_for_read(
            abs_path,
            fingerprint,
            normalized_source,
            analyzer,
            want,
            (self.read_token(), FileChangeStamp::default()),
        )
    }

    /// Use the token captured before reading and the stamp from the source handle. Even
    /// if invalidated, return the parse of that snapshot to the requesting reader.
    pub fn get_or_compute_bundle_for_read(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        normalized_source: &str,
        analyzer: &dyn AstAnalyzer,
        want: AstBundleRequest,
        read: (u64, FileChangeStamp),
    ) -> CachedAstBundle {
        self.compute_bundle(
            abs_path,
            BundleInput::Lexical(normalized_source),
            analyzer,
            want,
            (read.0, fingerprint, read.1),
        )
    }

    /// Skip canonicalization for paths originating from the workspace catalog.
    pub fn get_or_compute_bundle_canonical(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        normalized_source: &str,
        analyzer: &dyn AstAnalyzer,
        want: AstBundleRequest,
    ) -> CachedAstBundle {
        self.compute_bundle(
            abs_path,
            BundleInput::Canonical(normalized_source),
            analyzer,
            want,
            (self.read_token(), fingerprint, FileChangeStamp::default()),
        )
    }

    fn compute_bundle(
        &self,
        abs_path: &Path,
        input: BundleInput<'_>,
        analyzer: &dyn AstAnalyzer,
        want: AstBundleRequest,
        (token, fingerprint, stamp): (u64, FileFingerprint, FileChangeStamp),
    ) -> CachedAstBundle {
        let source_rev = content_rev(input.normalized());
        let lookup =
            |key: &Path| self.lookup_bundle_by_key(key, fingerprint, Some(&source_rev), want);
        let mut cache_key = lexical_ast_cache_key(abs_path);
        let (mut cached, mut missing, hit) = lookup(&cache_key);
        if !hit && matches!(input, BundleInput::Lexical(_)) {
            let canonical_key = normalize_ast_cache_key(abs_path);
            if canonical_key != cache_key {
                cache_key = canonical_key;
                (cached, missing, _) = lookup(&cache_key);
            }
        }
        if !missing.symbols && !missing.noise_spans && !missing.imports {
            return cached;
        }

        // Parse outside the lock. Merge only missing slices of the same source version.
        let computed = match input {
            BundleInput::Snapshot(source) => analyzer.analyze_source_imports(source),
            BundleInput::Lexical(text) | BundleInput::Canonical(text) => {
                analyzer.analyze_shared_bundle(abs_path, text, missing, fingerprint.len)
            }
        };
        if missing.symbols {
            cached.symbols = computed.symbols;
        }
        if missing.noise_spans {
            cached.noise_spans = computed.noise_spans;
        }
        if missing.imports {
            cached.imports = computed.imports;
        }

        let version = AstVersion {
            fingerprint,
            source_rev,
            stamp,
        };
        self.publish(cache_key, token, version, input.expected_stamp(), |entry| {
            if missing.symbols {
                entry.symbols = cached.symbols.clone();
            }
            if missing.noise_spans {
                entry.noise_spans = cached.noise_spans.clone();
            }
            if missing.imports {
                entry.imports = cached.imports.clone();
            }
        });
        cached
    }

    /// Looks up ONLY cached bundle slices without parsing on miss (lexical-first fast path).
    pub fn get_cached_bundle(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        want: AstBundleRequest,
    ) -> Option<CachedAstBundle> {
        let lex_key = lexical_ast_cache_key(abs_path);
        let (cached, missing, hit) = self.lookup_bundle_by_key(&lex_key, fingerprint, None, want);
        if hit && !missing.symbols && !missing.noise_spans && !missing.imports {
            return Some(cached);
        }
        let canon_key = normalize_ast_cache_key(abs_path);
        if canon_key != lex_key {
            let (c2, m2, h2) = self.lookup_bundle_by_key(&canon_key, fingerprint, None, want);
            if h2 && !m2.symbols && !m2.noise_spans && !m2.imports {
                return Some(c2);
            }
        }
        None
    }

    /// Looks up ONLY cached bundle slices without parsing on miss (zero syscalls for canonical paths).
    pub fn get_cached_bundle_canonical(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        want: AstBundleRequest,
    ) -> Option<CachedAstBundle> {
        let cache_key = lexical_ast_cache_key(abs_path);
        let (cached, missing, hit) = self.lookup_bundle_by_key(&cache_key, fingerprint, None, want);
        if hit && !missing.symbols && !missing.noise_spans && !missing.imports {
            Some(cached)
        } else {
            None
        }
    }

    /// For an already resolved workspace catalog path, derive the key and source
    /// revision once. Publish the parsed symbols and their rows together, subject
    /// to the token captured before reading the catalog and the same handle stamp.
    pub fn get_or_compute_catalog_symbol_index(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        normalized_source: &str,
        analyzer: &dyn AstAnalyzer,
        (token, stamp): (u64, FileChangeStamp),
        build: impl FnOnce(String, &[OutlineSymbol]) -> Arc<SymbolSearchIndex>,
    ) -> Arc<SymbolSearchIndex> {
        let key = lexical_ast_cache_key(abs_path);
        let source_rev = content_rev(normalized_source);
        let cached_symbols = {
            let mut guard = self.shard_for_read(&key, true);
            if let Some(entry) = guard.entries.get_mut(&key)
                && entry.version.fingerprint == fingerprint
                && entry.version.source_rev == source_rev
            {
                entry.last_used = self.next_clock();
                if let Some(index) = &entry.search_index {
                    return Arc::clone(index);
                }
                entry.symbols.clone()
            } else {
                None
            }
        };
        let symbols = cached_symbols.unwrap_or_else(|| {
            let request = AstBundleRequest {
                symbols: true,
                ..Default::default()
            };
            Arc::from(
                analyzer
                    .analyze_bundle(abs_path, normalized_source, request)
                    .symbols,
            )
        });
        let index = build(source_rev.clone(), &symbols);
        if index.source_rev == source_rev {
            let version = AstVersion {
                fingerprint,
                source_rev,
                stamp,
            };
            self.publish(key, token, version, None, |entry| {
                entry.symbols = Some(symbols);
                entry.search_index = Some(Arc::clone(&index));
            });
        }
        index
    }

    fn lookup_symbol_snapshot<T>(
        &self,
        abs_path: &Path,
        select: impl Fn(&AstCacheEntry) -> Option<T>,
    ) -> Option<T> {
        let lookup = |key: &Path| {
            let mut guard = self.shard_for_read(key, true);
            let entry = guard.entries.get_mut(key)?;
            let snapshot = select(entry)?;
            entry.last_used = self.next_clock();
            Some(snapshot)
        };
        let lexical = lexical_ast_cache_key(abs_path);
        lookup(&lexical).or_else(|| {
            let canonical = normalize_ast_cache_key(abs_path);
            (canonical != lexical).then(|| lookup(&canonical)).flatten()
        })
    }

    /// Look up an immutable snapshot by fingerprint without probing the live file.
    pub fn get_symbol_index(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
    ) -> Option<Arc<SymbolSearchIndex>> {
        self.lookup_symbol_snapshot(abs_path, |entry| {
            if entry.version.fingerprint != fingerprint {
                return None;
            }
            entry.search_index.clone()
        })
    }

    /// Direct searches may bypass the catalog. Verify the selected index or outline
    /// against the requested path after releasing the shard lock.
    pub fn get_verified_symbol_index(
        &self,
        abs_path: &Path,
        max_bytes: u64,
        token: u64,
        from_outline: impl FnOnce(CachedOutlineEntry) -> Arc<SymbolSearchIndex>,
    ) -> Option<Arc<SymbolSearchIndex>> {
        enum Hit {
            Index(Arc<SymbolSearchIndex>),
            Outline(CachedOutlineEntry),
        }
        let (mut version, hit) = self.lookup_symbol_snapshot(abs_path, |entry| {
            if entry.version.fingerprint.len > max_bytes {
                return None;
            }
            let hit = match &entry.search_index {
                Some(index) => Hit::Index(Arc::clone(index)),
                None => Hit::Outline(entry.outline()?),
            };
            Some((entry.version.clone(), hit))
        })?;
        if !version.verify(abs_path) {
            return None;
        }
        match hit {
            Hit::Index(index) => Some(index),
            Hit::Outline(outline) => {
                let index = from_outline(outline);
                self.put_symbol_index_for_read(
                    abs_path,
                    version.fingerprint,
                    Arc::clone(&index),
                    token,
                );
                Some(index)
            }
        }
    }

    pub fn put_symbol_index(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        index: Arc<SymbolSearchIndex>,
    ) {
        self.put_symbol_index_for_read(abs_path, fingerprint, index, self.read_token());
    }

    pub fn put_symbol_index_for_read(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        index: Arc<SymbolSearchIndex>,
        token: u64,
    ) {
        let key = normalize_ast_cache_key(abs_path);
        let mut version = {
            let guard = self.shard_for_key(&key).lock();
            let Some(entry) = guard.entries.get(&key) else {
                return;
            };
            if entry.version.fingerprint != fingerprint
                || entry.version.source_rev != index.source_rev
            {
                return;
            }
            entry.version.clone()
        };
        if !version.verify(&key) {
            return;
        }
        {
            let mut guard = self.shard_for_key(&key).lock();
            if guard.invalidated_at > token {
                return;
            }
            let Some(entry) = guard.entries.get_mut(&key) else {
                return;
            };
            if entry.version != version || entry.symbols.is_none() {
                return;
            }
            entry.search_index = Some(index);
            let new_bytes = estimate_entry_bytes(entry);
            self.adjust_total_bytes(entry.approx_bytes, new_bytes);
            entry.approx_bytes = new_bytes;
            entry.last_used = self.next_clock();
        }
        self.evict_if_over_cap();
    }

    fn get_outline_by_key(
        &self,
        cache_key: &Path,
        fingerprint: FileFingerprint,
    ) -> Option<CachedOutlineEntry> {
        let now = self.next_clock();
        let mut guard = self.shard_for_read(cache_key, true);
        let entry = guard.entries.get_mut(cache_key)?;
        if entry.version.fingerprint != fingerprint {
            return None;
        }
        let outline = entry.outline()?;
        entry.last_used = now;
        Some(outline)
    }

    /// Looks up a cached `(source_text, symbols)` pair for `quick_outline` (Auto encoding).
    pub fn get_outline(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
    ) -> Option<CachedOutlineEntry> {
        let lex_key = lexical_ast_cache_key(abs_path);
        if let Some(hit) = self.get_outline_by_key(&lex_key, fingerprint) {
            return Some(hit);
        }
        let canon_key = normalize_ast_cache_key(abs_path);
        if canon_key != lex_key {
            return self.get_outline_by_key(&canon_key, fingerprint);
        }
        None
    }

    /// Zero-syscall lookup of `(source_text, symbols)` when `abs_path` is already canonical.
    pub fn get_outline_canonical(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
    ) -> Option<CachedOutlineEntry> {
        let cache_key = lexical_ast_cache_key(abs_path);
        self.get_outline_by_key(&cache_key, fingerprint)
    }

    fn put_outline_by_key(
        &self,
        cache_key: PathBuf,
        fingerprint: FileFingerprint,
        source_text: Arc<str>,
        symbols: Arc<[OutlineSymbol]>,
        (token, stamp): (u64, FileChangeStamp),
    ) {
        let version = AstVersion {
            fingerprint,
            source_rev: content_rev(&normalize_crlf_cow(&source_text)),
            stamp,
        };
        self.publish(cache_key, token, version, None, |entry| {
            entry.source_text = Some(source_text);
            entry.symbols = Some(symbols);
        });
    }

    #[cfg(test)]
    pub(super) fn put_snapshot_outline(
        &self,
        path: &Path,
        fingerprint: FileFingerprint,
        source_text: Arc<str>,
        bytes: &[u8],
        (token, stamp): (u64, FileChangeStamp),
    ) {
        // Catalog paths already belong to the canonical root. Copy only this
        // record, so evicting one file never keeps an older generation mapped.
        let version = AstVersion {
            fingerprint,
            source_rev: content_rev(&normalize_crlf_cow(&source_text)),
            stamp,
        };
        let encoded = Arc::from(bytes);
        self.publish(lexical_ast_cache_key(path), token, version, None, |entry| {
            entry.source_text = Some(source_text);
            if entry.symbols.is_none() {
                entry.encoded_symbols = Some(encoded);
            }
        });
    }
    /// Inserts or updates a cached `(source_text, symbols)` pair for `quick_outline`.
    pub fn put_outline(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        source_text: Arc<str>,
        symbols: Arc<[OutlineSymbol]>,
    ) {
        self.put_outline_for_read(
            abs_path,
            fingerprint,
            source_text,
            symbols,
            (self.read_token(), FileChangeStamp::default()),
        );
    }

    /// Publish an outline only if its read is still current after symbol extraction.
    pub fn put_outline_for_read(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        source_text: Arc<str>,
        symbols: Arc<[OutlineSymbol]>,
        read: (u64, FileChangeStamp),
    ) {
        let cache_key = normalize_ast_cache_key(abs_path);
        self.put_outline_by_key(cache_key, fingerprint, source_text, symbols, read);
    }

    /// Skip canonicalization when `abs_path` is already canonical.
    pub fn put_outline_canonical(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        source_text: Arc<str>,
        symbols: Arc<[OutlineSymbol]>,
    ) {
        let token = self.read_token();
        let cache_key = lexical_ast_cache_key(abs_path);
        self.put_outline_by_key(
            cache_key,
            fingerprint,
            source_text,
            symbols,
            (token, FileChangeStamp::default()),
        );
    }

    fn remove_by_key(&self, cache_key: &Path) {
        let mut guard = self.shard_for_key(cache_key).lock();
        guard.invalidated_at = self.next_clock();
        if let Some(removed) = guard.entries.remove(cache_key) {
            self.adjust_total_bytes(removed.approx_bytes, 0);
        }
    }

    /// Immediately removes any cached AST entries for `abs_path`.
    pub fn invalidate_path(&self, abs_path: &Path) {
        let lex_key = lexical_ast_cache_key(abs_path);
        self.remove_by_key(&lex_key);
        let canon_key = normalize_ast_cache_key(abs_path);
        if canon_key != lex_key {
            self.remove_by_key(&canon_key);
        }
    }

    /// Zero-syscall invalidation for callers holding an already-canonical path.
    pub(super) fn invalidate_canonical_path(&self, abs_path: &Path) {
        let cache_key = lexical_ast_cache_key(abs_path);
        self.remove_by_key(&cache_key);
    }

    /// Drop cached parses whose fingerprints can no longer be trusted while a watch is suspended.
    pub(super) fn invalidate_root(&self, root: &Path) {
        let root_key = lexical_ast_cache_key(root);
        let mut removed_bytes = 0usize;
        for shard in &self.shards {
            let mut guard = shard.lock();
            guard.invalidated_at = self.next_clock();
            guard.entries.retain(|path, entry| {
                if path.starts_with(&root_key) {
                    removed_bytes += entry.approx_bytes;
                    false
                } else {
                    true
                }
            });
        }
        if removed_bytes > 0 {
            self.adjust_total_bytes(removed_bytes, 0);
        }
    }

    /// Current approximate memory usage in bytes.
    pub fn approx_bytes(&self) -> usize {
        self.total_bytes.load(Ordering::Relaxed)
    }

    fn evict_if_over_cap(&self) {
        if self.total_bytes.load(Ordering::Relaxed) <= self.max_bytes {
            return;
        }
        let _evict_guard = self.evict_lock.lock();
        if self.total_bytes.load(Ordering::Relaxed) <= self.max_bytes {
            return;
        }
        let target_bytes = self.max_bytes.saturating_mul(3) / 4;
        let mut keys_by_age: Vec<(u64, usize, PathBuf)> = Vec::new();
        for (shard_idx, shard) in self.shards.iter().enumerate() {
            let guard = shard.lock();
            for (k, v) in &guard.entries {
                keys_by_age.push((v.last_used, shard_idx, k.clone()));
            }
        }
        keys_by_age.sort_unstable_by_key(|(ts, _, _)| *ts);
        for (_, shard_idx, key) in keys_by_age {
            if self.total_bytes.load(Ordering::Relaxed) <= target_bytes {
                break;
            }
            let mut guard = self.shards[shard_idx].lock();
            if let Some(removed) = guard.entries.remove(&key) {
                self.adjust_total_bytes(removed.approx_bytes, 0);
            }
        }
    }
}

#[inline]
fn lexical_ast_cache_key(path: &Path) -> PathBuf {
    super::repo::abs_lookup_key(path)
}

fn normalize_ast_cache_key(path: &Path) -> PathBuf {
    lexical_ast_cache_key(&crate::paths::canonicalize_best_effort(path))
}

#[inline]
fn shard_index_for_key(key: &Path) -> usize {
    let mut h = super::trigram_hash::FastU32Hasher::default();
    key.hash(&mut h);
    (h.finish() as usize) & (AST_CACHE_SHARDS - 1)
}

fn estimate_entry_bytes(entry: &AstCacheEntry) -> usize {
    let text_bytes = entry.source_text.as_ref().map_or(0, |s| s.len());
    let sym_bytes = entry.symbols.as_ref().map_or(0, |v| symbol_bytes(v));
    let noise_bytes = entry.noise_spans.as_ref().map_or(0, |v| v.len() * 24);
    let imp_bytes = entry.imports.as_ref().map_or(0, |v| {
        v.iter()
            .map(|import| {
                size_of::<ImportedModule>()
                    + import.specifier.len()
                    + import.kind.len()
                    + import.alias.as_ref().map_or(0, String::len)
            })
            .sum::<usize>()
    });
    let index_bytes = entry
        .search_index
        .as_ref()
        .map_or(0, |index| index.approx_bytes());
    text_bytes
        + sym_bytes
        + entry
            .encoded_symbols
            .as_ref()
            .map_or(0, |bytes| bytes.len())
        + noise_bytes
        + imp_bytes
        + index_bytes
        + entry.version.source_rev.capacity()
        + 128
}

fn symbol_bytes(syms: &[OutlineSymbol]) -> usize {
    // Keep the existing per-symbol allowance for short names, but account for
    // identifiers that now extend beyond the old 80-character display limit.
    syms.iter()
        .map(|s| 160 + s.name.capacity().saturating_sub(80) + symbol_bytes(&s.children))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AstBundle, NoiseKind};
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    fn fixture_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agy-ast-cache-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct CountingAnalyzer {
        calls: AtomicUsize,
        symbol_calls: AtomicUsize,
        import_calls: AtomicUsize,
    }

    impl CountingAnalyzer {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                symbol_calls: AtomicUsize::new(0),
                import_calls: AtomicUsize::new(0),
            }
        }
    }

    impl AstAnalyzer for CountingAnalyzer {
        fn is_supported_path(&self, _path: &Path) -> bool {
            true
        }

        fn extract_symbols(&self, _path: &Path, _lines: &[&str]) -> Vec<OutlineSymbol> {
            Vec::new()
        }

        fn analyze_bundle(&self, _path: &Path, source: &str, req: AstBundleRequest) -> AstBundle {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let symbols = if req.symbols {
                self.symbol_calls.fetch_add(1, Ordering::SeqCst);
                vec![OutlineSymbol {
                    name: format!("sym_{}", source.len()),
                    kind: "fn".to_string(),
                    start_line: 1,
                    end_line: 1,
                    decl_line: 1,
                    exported: true,
                    inline_test: false,
                    name_position: None,
                    detail: None,
                    fields: Vec::new(),
                    children: Vec::new(),
                }]
            } else {
                Vec::new()
            };
            let noise_spans = if req.noise_spans {
                vec![NoiseSpan {
                    line: 1,
                    start_byte: 0,
                    end_byte: 2,
                    kind: NoiseKind::Comment,
                }]
            } else {
                Vec::new()
            };
            let imports = if req.imports {
                self.import_calls.fetch_add(1, Ordering::SeqCst);
                vec![ImportedModule {
                    alias: None,
                    specifier: format!("mod_{}", source.len()),
                    kind: "use".to_string(),
                    line: 1,
                    end_line: 1,
                    is_reexport: false,
                }]
            } else {
                Vec::new()
            };
            AstBundle {
                symbols,
                noise_spans,
                imports,
            }
        }
    }

    fn sample_symbol(name: &str) -> OutlineSymbol {
        OutlineSymbol {
            name: name.to_string(),
            kind: "fn".to_string(),
            start_line: 1,
            end_line: 2,
            decl_line: 1,
            exported: true,
            inline_test: false,
            name_position: None,
            detail: None,
            fields: Vec::new(),
            children: Vec::new(),
        }
    }

    #[test]
    fn snapshot_outlines_decode_on_demand_and_obey_invalidation_and_memory_limits() {
        let dir = fixture_dir("snapshot");
        let file = dir.join("a.rs");
        let key = lexical_ast_cache_key(&file);
        let text: Arc<str> = Arc::from("fn demo() {}");
        fs::write(&file, text.as_bytes()).unwrap();
        let (fp, stamp) = FileChangeStamp::probe_regular_file(&file).unwrap();
        let cache = FileAstCache::new(4096);
        let encoded = serde_json::to_vec(&[sample_symbol("demo")]).unwrap();
        let token = cache.read_token();
        cache.put_snapshot_outline(&file, fp, Arc::clone(&text), &encoded, (token, stamp));
        {
            let guard = cache.shard_for_key(&key).lock();
            let entry = &guard.entries[&key];
            assert!(entry.symbols.is_none());
            assert_eq!(entry.encoded_symbols.as_deref(), Some(encoded.as_slice()));
            assert_eq!(cache.approx_bytes(), entry.approx_bytes);
        }
        assert_eq!(
            cache.get_outline(&file, fp).unwrap().symbols[0].name,
            "demo"
        );
        {
            let guard = cache.shard_for_key(&key).lock();
            let entry = &guard.entries[&key];
            assert!(entry.encoded_symbols.is_none());
            assert_eq!(cache.approx_bytes(), estimate_entry_bytes(entry));
        }
        cache.invalidate_path(&file);
        cache.put_snapshot_outline(&file, fp, Arc::clone(&text), &encoded, (token, stamp));
        assert!(cache.get_outline(&file, fp).is_none());
        assert_eq!(cache.approx_bytes(), 0);
        cache.put_snapshot_outline(&file, fp, text, b"[", (cache.read_token(), stamp));
        assert!(cache.get_outline(&file, fp).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lru_eviction_reclaims_least_recently_used_entries_past_budget() {
        // Each entry has 600 B of text, one 160 B symbol, a 12 B revision and 128 B overhead.
        // Two entries fit the 1,800 B eviction target. Adding a third exceeds the 2,400 B cap.
        let cache = FileAstCache::new(2_400);
        let payload: Arc<str> = Arc::from("x".repeat(600));
        let dir = fixture_dir("lru");
        let insert = |name: &str| {
            let path = dir.join(format!("{name}.rs"));
            fs::write(&path, payload.as_bytes()).unwrap();
            let fp = FileFingerprint::from_path(&path).unwrap();
            cache.put_outline(
                &path,
                fp,
                Arc::clone(&payload),
                Arc::from([sample_symbol(name)]),
            );
            (path, fp)
        };
        let (path_a, fp_a) = insert("a");
        let (path_b, fp_b) = insert("b");
        // Touch A so B becomes the least-recently-used entry.
        assert!(cache.get_outline(&path_b, fp_b).is_some());
        assert!(cache.get_outline(&path_a, fp_a).is_some());

        // Inserting C pushes total bytes over budget; LRU eviction must drop B while keeping A & C.
        let (path_c, fp_c) = insert("c");

        assert!(
            cache.approx_bytes() <= 2_400,
            "cache bytes {} must stay within budget",
            cache.approx_bytes()
        );
        assert!(
            cache.get_outline(&path_b, fp_b).is_none(),
            "oldest entry B must be evicted"
        );
        assert!(
            cache.get_outline(&path_a, fp_a).is_some(),
            "recently touched A must remain"
        );
        assert!(
            cache.get_outline(&path_c, fp_c).is_some(),
            "newest entry C must remain"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shared_bundle_preserves_cache_hook_and_distinguishes_empty_from_missing() {
        struct Legacy;
        impl AstAnalyzer for Legacy {
            fn is_supported_path(&self, _: &Path) -> bool {
                true
            }
            fn extract_symbols(&self, _: &Path, _: &[&str]) -> Vec<OutlineSymbol> {
                unreachable!()
            }
            fn analyze_cached_bundle(
                &self,
                _: &Path,
                source: &str,
                req: AstBundleRequest,
                file_bytes: u64,
            ) -> AstBundle {
                assert_eq!((source, file_bytes), ("x\n", 3));
                assert!(req.imports && !req.symbols && !req.noise_spans);
                AstBundle {
                    symbols: vec![sample_symbol("unrequested")],
                    ..AstBundle::default()
                }
            }
        }
        let req = AstBundleRequest {
            symbols: false,
            noise_spans: false,
            imports: true,
        };
        let result = Legacy.analyze_shared_bundle(Path::new("file.rs"), "x\n", req, 3);
        assert!(result.imports.unwrap().is_empty());
        assert!(result.symbols.is_none() && result.noise_spans.is_none());
    }

    #[test]
    fn fingerprint_change_invalidates_stale_outline_and_bundle_and_caches_partial_slices() {
        let cache = FileAstCache::new(1024 * 1024);
        let analyzer = CountingAnalyzer::new();
        let dir = fixture_dir("fingerprint");
        let path = dir.join("sample.rs");
        fs::write(&path, "fn v1() {}").unwrap();
        let fp1 = FileFingerprint::from_path(&path).unwrap();

        // Populate outline with fp1.
        cache.put_outline(
            &path,
            fp1,
            Arc::from("fn v1() {}"),
            Arc::from([sample_symbol("v1")]),
        );
        assert!(cache.get_outline(&path, fp1).is_some());

        // Request symbols + imports under fp1: symbols hit from put_outline, only imports parsed!
        let b1 = cache.get_or_compute_bundle(
            &path,
            fp1,
            "fn v1() {}",
            &analyzer,
            AstBundleRequest {
                symbols: true,
                noise_spans: false,
                imports: true,
            },
        );
        assert_eq!(b1.symbols.as_ref().unwrap()[0].name, "v1");
        assert_eq!(b1.imports.as_ref().unwrap()[0].specifier, "mod_10");
        assert_eq!(analyzer.calls.load(Ordering::SeqCst), 1);
        assert_eq!(analyzer.symbol_calls.load(Ordering::SeqCst), 0);
        assert_eq!(analyzer.import_calls.load(Ordering::SeqCst), 1);

        // A repeated request shares the very same allocation.
        let repeated = cache.get_or_compute_bundle(
            &path,
            fp1,
            "fn v1() {}",
            &analyzer,
            AstBundleRequest {
                symbols: true,
                noise_spans: false,
                imports: true,
            },
        );
        assert_eq!(analyzer.calls.load(Ordering::SeqCst), 1);

        assert!(Arc::ptr_eq(
            b1.imports.as_ref().unwrap(),
            repeated.imports.as_ref().unwrap()
        ));

        // Fingerprint changes to fp2 -> recomputes requested slices and discards stale outline text.
        fs::write(&path, "fn v2_longer_body() {}").unwrap();
        let fp2 = FileFingerprint::from_path(&path).unwrap();
        assert_ne!(fp1, fp2);
        assert!(cache.get_outline(&path, fp2).is_none());
        let b2 = cache.get_or_compute_bundle(
            &path,
            fp2,
            "fn v2_longer_body() {}",
            &analyzer,
            AstBundleRequest {
                symbols: true,
                noise_spans: true,
                imports: true,
            },
        );
        assert_eq!(b2.symbols.as_ref().unwrap()[0].name, "sym_22");
        assert_eq!(b2.imports.as_ref().unwrap()[0].specifier, "mod_22");
        assert!(b2.noise_spans.is_some());
        assert_eq!(analyzer.calls.load(Ordering::SeqCst), 2);
        assert_eq!(analyzer.symbol_calls.load(Ordering::SeqCst), 1);
        assert!(cache.get_outline(&path, fp1).is_none());
        assert!(
            cache.get_outline(&path, fp2).is_none(),
            "source_text from fp1 must be cleared on fingerprint mismatch"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ast_invalidation_during_parse_preserves_newer_publication_and_accounting() {
        struct PausedAnalyzer {
            entered: mpsc::Sender<()>,
            resume: Mutex<mpsc::Receiver<()>>,
        }
        impl AstAnalyzer for PausedAnalyzer {
            fn is_supported_path(&self, _: &Path) -> bool {
                true
            }
            fn extract_symbols(&self, _: &Path, _: &[&str]) -> Vec<OutlineSymbol> {
                self.entered.send(()).unwrap();
                self.resume
                    .lock()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                vec![sample_symbol("in_flight")]
            }
        }

        let dir = fixture_dir("concurrent");
        let path = dir.join("same.rs");
        let source = "fn same() {}";
        fs::write(&path, source).unwrap();
        let fp = FileFingerprint::from_path(&path).unwrap();
        let cache = FileAstCache::new(1024 * 1024);
        let (entered, waiting) = mpsc::channel();
        let (resume, receiver) = mpsc::channel();
        let analyzer = PausedAnalyzer {
            entered,
            resume: Mutex::new(receiver),
        };
        let want = AstBundleRequest {
            symbols: true,
            imports: true,
            ..Default::default()
        };
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                cache.get_or_compute_bundle_canonical(&path, fp, source, &analyzer, want)
            });
            waiting.recv_timeout(Duration::from_secs(10)).unwrap();
            // No file change: only the shard generation can detect this invalidation on a miss.
            cache.invalidate_canonical_path(&path);
            cache.put_outline(
                &path,
                fp,
                Arc::from(source),
                Arc::from([sample_symbol("current")]),
            );
            let bytes = cache.approx_bytes();
            resume.send(()).unwrap();
            assert_eq!(reader.join().unwrap().symbols.unwrap()[0].name, "in_flight");
            assert_eq!(
                cache.get_outline(&path, fp).unwrap().symbols[0].name,
                "current"
            );
            assert!(
                cache.get_cached_bundle(&path, fp, want).is_none(),
                "stale imports were merged"
            );
            assert_eq!(cache.approx_bytes(), bytes);
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ast_read_token_precedes_source_and_guards_empty_root_and_symbol_index() {
        let dir = fixture_dir("read-token");
        let path = dir.join("same.rs");
        fs::write(&path, "fn same() {}").unwrap();
        let cache = FileAstCache::new(1024 * 1024);
        let token = cache.read_token();
        let (source, fp, stamp) = read_stamped_text_auto_gb(&path, 1024).unwrap();
        cache.invalidate_root(&dir);
        let want = AstBundleRequest {
            symbols: true,
            ..Default::default()
        };
        let local = cache.get_or_compute_bundle_for_read(
            &path,
            fp,
            &source,
            &CountingAnalyzer::new(),
            want,
            (token, stamp),
        );
        assert!(local.symbols.is_some());
        assert!(cache.get_cached_bundle(&path, fp, want).is_none());
        cache.put_outline_for_read(
            &path,
            fp,
            Arc::from(source.as_str()),
            Arc::from([]),
            (token, stamp),
        );
        assert!(cache.get_outline(&path, fp).is_none());
        assert_eq!(cache.approx_bytes(), 0);

        let index = Arc::new(SymbolSearchIndex {
            relative_path: "same.rs".into(),
            source_rev: content_rev(&source),
            path_words: String::new(),
            rows: Box::new([]),
        });
        cache.put_outline(&path, fp, Arc::from(source), Arc::from([]));
        assert!(cache.get_outline(&path, fp).is_some());
        cache.put_symbol_index_for_read(&path, fp, Arc::clone(&index), token);
        assert!(cache.get_symbol_index(&path, fp).is_none());
        cache.put_symbol_index_for_read(&path, fp, index, cache.read_token());
        assert!(cache.get_symbol_index(&path, fp).is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn verified_symbol_lookup_checks_source_when_the_cached_stamp_is_missing() {
        let dir = fixture_dir("unstamped-symbol");
        let path = dir.join("same.rs");
        let source = "fn old() {}";
        fs::write(&path, source).unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let fp = FileFingerprint::from_path(&path).unwrap();
        let cache = FileAstCache::new(1024 * 1024);
        cache.put_outline(
            &path,
            fp,
            Arc::from(source),
            Arc::from([sample_symbol("old")]),
        );
        // Simulate a filesystem without a change clock, including on Windows.
        let key = normalize_ast_cache_key(&path);
        {
            let mut shard = cache.shard_for_key(&key).lock();
            shard.entries.get_mut(&key).unwrap().version.stamp = FileChangeStamp::default();
        }
        fs::write(&path, "fn new() {}").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(FileFingerprint::from_path(&path), Some(fp));
        let hit = cache.get_verified_symbol_index(&path, 1024, cache.read_token(), |_| {
            panic!("must reject stale outline before building rows")
        });
        assert!(hit.is_none());
        assert_eq!(
            cache.get_outline(&path, fp).unwrap().source_text.as_ref(),
            source
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn source_imports_use_the_original_token_and_only_publish_normalized_results() {
        struct InvalidateDuringParse<'a>(&'a FileAstCache);

        impl AstAnalyzer for InvalidateDuringParse<'_> {
            fn is_supported_path(&self, _: &Path) -> bool {
                true
            }

            fn extract_symbols(&self, _: &Path, _: &[&str]) -> Vec<OutlineSymbol> {
                unreachable!()
            }

            fn extract_imports(&self, path: &Path, text: &str) -> Vec<ImportedModule> {
                assert_eq!(text, "mod one;\n");
                self.0.invalidate_path(path);
                Vec::new()
            }
        }

        let dir = fixture_dir("snapshot-token");
        let path = dir.join("same.rs");
        fs::write(&path, "mod one;\r\n").unwrap();
        let cache = FileAstCache::new(1024 * 1024);
        let analyzer = CountingAnalyzer::new();
        let first = cache.read_source_canonical(&path, 1024).unwrap();
        let (fp, _) = first.version();
        assert_eq!(first.raw(), "mod one;\r\n");
        assert!(std::ptr::eq(first.normalized(), first.normalized()));
        // No competing entry and no file change. Only a pre-read token
        // prevents this invalidated miss from being published.
        cache.invalidate_path(&dir.join("SAME.RS"));
        assert_eq!(first.imports(&analyzer)[0].specifier, "mod_9");
        assert_eq!(cache.approx_bytes(), 0);
        let next = cache.read_source_canonical(&path, 1024).unwrap();
        assert!(next.imports(&InvalidateDuringParse(&cache)).is_empty());
        assert_eq!(cache.approx_bytes(), 0);

        let fresh = cache.read_source_canonical(&path, 1024).unwrap();
        let current = fresh.imports(&analyzer);
        let hit = cache.get_or_compute_bundle_canonical(
            &path,
            fp,
            fresh.normalized(),
            &analyzer,
            AstBundleRequest::IMPORTS,
        );
        assert!(Arc::ptr_eq(&current, &hit.imports.unwrap()));
        assert_eq!(analyzer.import_calls.load(Ordering::SeqCst), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn source_imports_reject_ambiguous_index_reads_and_replaced_files() {
        use crate::workspace::{IndexedDecodeKind, IndexedFile};

        let dir = fixture_dir("snapshot-replaced");
        let path = dir.join("same.rs");
        let raw = "mod old;\r\n\n";
        fs::write(&path, raw).unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let cache = FileAstCache::new(1024 * 1024);
        let token = cache.read_token();
        let disk = cache.read_source_canonical(&path, 1024).unwrap();
        let (fingerprint, stamp) = disk.version();
        let mut file = IndexedFile {
            id: 0,
            rel_posix: "same.rs".into(),
            abs_path: path.clone(),
            fingerprint,
            stamp,
            stamp_stable_at_read: false,
            version: 1,
            decode_kind: IndexedDecodeKind::Utf8,
            text: Some(Arc::from(raw)),
        };
        let live = (fingerprint, stamp);
        assert!(cache.indexed_source(&file, token, live).is_none());
        file.stamp_stable_at_read = true;
        file.stamp = FileChangeStamp::default();
        assert!(
            cache
                .indexed_source(&file, token, (fingerprint, file.stamp))
                .is_none()
        );
        file.stamp = stamp;
        let indexed = cache.indexed_source(&file, token, live).unwrap();
        assert!(std::ptr::eq(indexed.raw(), file.text.as_deref().unwrap()));

        // Distinct file identity with the same size and restored mtime.
        fs::rename(&path, dir.join("previous.rs")).unwrap();
        // A reread must also reject a replacement with the same LF revision.
        for replacement in ["mod new;\r\n\n", "mod old;\n\r\n"] {
            fs::write(&path, replacement).unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
            let now = FileChangeStamp::probe_regular_file(&path).unwrap();
            assert_eq!(now.0, fingerprint);
            assert_ne!(now.1, stamp);
            assert!(cache.indexed_source(&file, token, now).is_none());
            for old in [&disk, &indexed] {
                assert_eq!(old.imports(&CountingAnalyzer::new()).len(), 1);
                assert!(
                    cache
                        .get_cached_bundle(&path, fingerprint, AstBundleRequest::IMPORTS)
                        .is_none()
                );
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn source_read_rejects_redirected_catalog_paths_and_preserves_long_path_keys() {
        use crate::paths::to_windows_io_path;

        let dir = fixture_dir("snapshot-keys");
        let long = dir
            .join("nested".repeat(25))
            .join("deep".repeat(25))
            .join("file.rs");
        let io_path = to_windows_io_path(&long);
        assert_ne!(*io_path, long);
        fs::create_dir_all(io_path.parent().unwrap()).unwrap();
        fs::write(&io_path, "mod one;\r\n").unwrap();
        let cache = FileAstCache::new(1024 * 1024);
        let source = cache.read_source_canonical(&io_path, 1024).unwrap();
        let imports = source.imports(&CountingAnalyzer::new());
        let hit = cache
            .get_cached_bundle_canonical(&long, source.version().0, AstBundleRequest::IMPORTS)
            .unwrap();
        assert!(Arc::ptr_eq(&imports, &hit.imports.unwrap()));
        cache.invalidate_canonical_path(&long);
        assert_eq!(cache.approx_bytes(), 0);

        // Replace just the intermediate directory, leaving the leaf a regular file.
        let tracked = dir.join("tracked");
        let outside = dir.join("outside");
        fs::create_dir_all(&tracked).unwrap();
        let path = tracked.join("same.rs");
        fs::write(&path, "mod old;\r\n").unwrap();
        let previous = cache.read_source_canonical(&path, 1024).unwrap();
        fs::rename(&tracked, &outside).unwrap();
        fs::write(outside.join("same.rs"), "mod new;\r\n").unwrap();
        let result = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&tracked)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(FileChangeStamp::probe_regular_file(&path).is_some());
        previous.imports(&CountingAnalyzer::new());
        assert_eq!(cache.approx_bytes(), 0);
        let redirected = cache.read_source_canonical(&path, 1024).is_some();
        fs::remove_dir(&tracked).unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert!(!redirected, "a junction replaced the catalog directory");
    }

    #[test]
    fn source_index_restarts_a_read_after_an_earlier_invalidation_in_the_same_shard() {
        use crate::workspace::{IndexedDecodeKind, IndexedFile};

        let dir = fixture_dir("snapshot-shard");
        let path = dir.join("clean.rs");
        fs::write(&path, "mod one;\r\n").unwrap();
        let cache = FileAstCache::new(1024 * 1024);
        let token = cache.read_token();
        let (raw, fingerprint, stamp) = read_stamped_text_auto_gb(&path, 1024).unwrap();
        let file = IndexedFile {
            id: 0,
            rel_posix: "clean.rs".into(),
            abs_path: path.clone(),
            fingerprint,
            stamp,
            stamp_stable_at_read: true,
            version: 1,
            decode_kind: IndexedDecodeKind::Utf8,
            text: Some(Arc::from(raw)),
        };
        let shard = shard_index_for_key(&lexical_ast_cache_key(&path));
        let dirty = (0..1024)
            .map(|i| dir.join(format!("dirty{i}.rs")))
            .find(|other| shard_index_for_key(&lexical_ast_cache_key(other)) == shard)
            .unwrap();
        cache.invalidate_path(&dirty);
        let live = FileChangeStamp::probe_regular_file(&path).unwrap();
        let source = cache
            .indexed_source(&file, token, live)
            .or_else(|| cache.read_source_canonical(&path, 1024))
            .unwrap();
        let imports = source.imports(&CountingAnalyzer::new());
        let hit = cache.get_cached_bundle_canonical(&path, fingerprint, AstBundleRequest::IMPORTS);
        fs::remove_dir_all(dir).unwrap();
        assert!(Arc::ptr_eq(
            &imports,
            &hit.expect("fresh imports").imports.unwrap()
        ));
    }

    #[test]
    fn ast_publication_rechecks_handle_stamp_after_same_fingerprint_replacement() {
        let dir = fixture_dir("stamp");
        let path = dir.join("same.rs");
        fs::write(&path, "fn old() {}").unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let cache = FileAstCache::new(1024 * 1024);
        let token = cache.read_token();
        let (old, fp, stamp) = read_stamped_text_auto_gb(&path, 1024).unwrap();
        // Keep the original file alive to force a distinct file identity, even on a coarse clock.
        fs::rename(&path, dir.join("previous.rs")).unwrap();
        fs::write(&path, "fn new() {}").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(FileFingerprint::from_path(&path), Some(fp));
        if FileChangeStamp::has_probe() {
            assert_ne!(stamp, FileChangeStamp::default());
            assert_ne!(FileChangeStamp::for_path(&path, fp), Some(stamp));
        }
        let want = AstBundleRequest {
            symbols: true,
            ..Default::default()
        };
        let analyzer = CountingAnalyzer::new();
        cache.get_or_compute_bundle_for_read(&path, fp, &old, &analyzer, want, (token, stamp));
        cache.get_or_compute_bundle(&path, fp, &old, &analyzer, want);
        assert!(cache.get_cached_bundle(&path, fp, want).is_none());
        cache.put_outline(
            &path,
            fp,
            Arc::from("fn new() {}"),
            Arc::from([sample_symbol("new")]),
        );
        let late =
            cache.get_or_compute_bundle_for_read(&path, fp, &old, &analyzer, want, (token, stamp));
        assert_eq!(late.symbols.unwrap()[0].name, "sym_11");
        assert_eq!(cache.get_outline(&path, fp).unwrap().symbols[0].name, "new");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn path_key_normalization_matches_across_formats_case_and_deleted_files() {
        let dir = fixture_dir("norm");
        let sub = dir.join("SubDir");
        std::fs::create_dir_all(&sub).expect("mkdir sub");
        let file = sub.join("CamelCase.rs");
        std::fs::write(&file, "pub fn hi() {}\n").expect("write file");
        let fp = FileFingerprint::from_path(&file).expect("stat file");

        let cache = FileAstCache::new(1024 * 1024);
        // Put via non-canonical path containing `..` segment.
        let messy_path = sub.join("..").join("SubDir").join("CamelCase.rs");
        cache.put_outline(
            &messy_path,
            fp,
            Arc::from("pub fn hi() {}\n"),
            Arc::from([sample_symbol("hi")]),
        );

        let canon_path = crate::paths::canonicalize_best_effort(&file);
        assert!(
            cache.get_outline(&canon_path, fp).is_some(),
            "canonical path must hit entry inserted via messy path"
        );

        let flipped = PathBuf::from(
            canon_path
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_uppercase(),
        );
        assert!(
            cache.get_outline(&flipped, fp).is_some(),
            "Windows uppercase/slash path variant must hit same AST cache entry"
        );

        // Delete file first, then invalidate via alternate/non-canonical path: must still evict!
        std::fs::remove_file(&file).expect("remove file");
        let invalidate_arg = PathBuf::from(
            file.to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase(),
        );
        cache.invalidate_path(&invalidate_arg);
        assert!(
            cache.get_outline(&canon_path, fp).is_none(),
            "invalidate_path after deletion must evict cached entry"
        );
        assert_eq!(cache.approx_bytes(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    mod ast_cache_key_proptests {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 64,
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn prop_ast_cache_keys_agree_across_long_paths_verbatim_slashes_and_case(
                drive in prop_oneof![Just('C'), Just('c'), Just('D'), Just('d')],
                segs in proptest::collection::vec("[A-Za-z][A-Za-z0-9_-]{8,16}", 10..18),
                leaf in "[A-Za-z][A-Za-z0-9_-]{4,12}",
            ) {
                let joined_bs = segs.join("\\");
                let joined_fs = segs.join("/");
                let plain = PathBuf::from(format!("{drive}:\\{joined_bs}\\{leaf}.rs"));
                let verbatim = PathBuf::from(format!(r"\\?\{drive}:\{joined_bs}\{leaf}.rs"));
                let flipped_slash_case = PathBuf::from(format!(
                    "{}:/{}/{}.RS",
                    drive.to_ascii_lowercase(),
                    joined_fs.to_ascii_uppercase(),
                    leaf.to_ascii_uppercase()
                ));
                let with_dotdot = PathBuf::from(format!(
                    "{drive}:\\{joined_bs}\\detour\\..\\{leaf}.rs"
                ));

                let k_plain = lexical_ast_cache_key(&plain);
                let k_verbatim = lexical_ast_cache_key(&verbatim);
                let k_flipped = lexical_ast_cache_key(&flipped_slash_case);
                let k_dotdot = lexical_ast_cache_key(&with_dotdot);

                prop_assert_eq!(&k_plain, &k_verbatim);
                prop_assert_eq!(&k_plain, &k_flipped);
                prop_assert_eq!(&k_plain, &k_dotdot);
                prop_assert_eq!(lexical_ast_cache_key(&k_plain), k_plain);
            }
        }
    }
}
