//! Fingerprint-verified, memory-bounded per-file AST and outline cache.
//!
//! Caches parsed symbols, noise spans, and imports across `quick_outline`,
//! `batch_search`, `dep_graph`, `diff_impact`, `refs`, `repo_map`, and `pack`
//! without violating L0 Tree-sitter isolation: callers pass `&dyn AstAnalyzer` on cache misses.

use crate::{AstAnalyzer, AstBundleRequest, ImportedModule, NoiseSpan, OutlineSymbol};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::Metadata;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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

struct AstCacheEntry {
    fingerprint: FileFingerprint,
    source_text: Option<Arc<str>>,
    symbols: Option<Arc<[OutlineSymbol]>>,
    search_index: Option<Arc<SymbolSearchIndex>>,
    noise_spans: Option<Arc<[NoiseSpan]>>,
    imports: Option<Arc<[ImportedModule]>>,
    approx_bytes: usize,
    last_used: u64,
}

const AST_CACHE_SHARDS: usize = 16;

struct AstCacheShard {
    entries: HashMap<PathBuf, AstCacheEntry>,
}

/// Thread-safe, sharded, LRU-evicting per-file AST cache shared across all MCP tools.
pub struct FileAstCache {
    max_bytes: usize,
    shards: [Mutex<AstCacheShard>; AST_CACHE_SHARDS],
    total_bytes: AtomicUsize,
    clock: AtomicU64,
    evict_lock: Mutex<()>,
}

impl FileAstCache {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            shards: std::array::from_fn(|_| {
                Mutex::new(AstCacheShard {
                    entries: HashMap::new(),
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

    fn lookup_bundle_by_key(
        &self,
        cache_key: &Path,
        fingerprint: FileFingerprint,
        want: AstBundleRequest,
    ) -> (CachedAstBundle, AstBundleRequest, bool) {
        let mut missing = AstBundleRequest::default();
        let mut cached = CachedAstBundle::default();
        let now = self.next_clock();
        let mut guard = self.shard_for_key(cache_key).lock();
        if let Some(entry) = guard.entries.get_mut(cache_key)
            && entry.fingerprint == fingerprint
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

    fn store_bundle_by_key(
        &self,
        cache_key: PathBuf,
        fingerprint: FileFingerprint,
        cached: &CachedAstBundle,
    ) {
        let now = self.next_clock();
        {
            let mut guard = self.shard_for_key(&cache_key).lock();
            let old_bytes = guard
                .entries
                .get(&cache_key)
                .map(|e| e.approx_bytes)
                .unwrap_or(0);
            let entry = guard
                .entries
                .entry(cache_key)
                .or_insert_with(|| AstCacheEntry {
                    fingerprint,
                    source_text: None,
                    symbols: None,
                    search_index: None,
                    noise_spans: None,
                    imports: None,
                    approx_bytes: 0,
                    last_used: now,
                });
            if entry.fingerprint != fingerprint {
                entry.fingerprint = fingerprint;
                entry.source_text = None;
                entry.symbols = None;
                entry.search_index = None;
                entry.noise_spans = None;
                entry.imports = None;
            }
            entry.last_used = now;
            if let Some(ref s) = cached.symbols {
                entry.symbols = Some(Arc::clone(s));
            }
            if let Some(ref n) = cached.noise_spans {
                entry.noise_spans = Some(Arc::clone(n));
            }
            if let Some(ref i) = cached.imports {
                entry.imports = Some(Arc::clone(i));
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
        let lex_key = lexical_ast_cache_key(abs_path);
        let (mut cached, mut missing, hit) = self.lookup_bundle_by_key(&lex_key, fingerprint, want);
        let cache_key = if hit {
            lex_key
        } else {
            let canon_key = normalize_ast_cache_key(abs_path);
            if canon_key != lex_key {
                let (c2, m2, _) = self.lookup_bundle_by_key(&canon_key, fingerprint, want);
                cached = c2;
                missing = m2;
            }
            canon_key
        };

        if !missing.symbols && !missing.noise_spans && !missing.imports {
            return cached;
        }

        // Parse completely outside the lock so all Rayon threads run concurrently.
        let computed = analyzer.analyze_bundle(abs_path, normalized_source, missing);
        if missing.symbols {
            cached.symbols = Some(Arc::from(computed.symbols));
        }
        if missing.noise_spans {
            cached.noise_spans = Some(Arc::from(computed.noise_spans));
        }
        if missing.imports {
            cached.imports = Some(Arc::from(computed.imports));
        }

        self.store_bundle_by_key(cache_key, fingerprint, &cached);
        cached
    }

    /// Zero-syscall variant of `get_or_compute_bundle` for callers whose `abs_path` is already
    /// canonicalized (e.g. paths originating from a `WorkspaceEngine` tracked catalog).
    pub fn get_or_compute_bundle_canonical(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        normalized_source: &str,
        analyzer: &dyn AstAnalyzer,
        want: AstBundleRequest,
    ) -> CachedAstBundle {
        let cache_key = lexical_ast_cache_key(abs_path);
        let (mut cached, missing, _) = self.lookup_bundle_by_key(&cache_key, fingerprint, want);
        if !missing.symbols && !missing.noise_spans && !missing.imports {
            return cached;
        }

        let computed = analyzer.analyze_bundle(abs_path, normalized_source, missing);
        if missing.symbols {
            cached.symbols = Some(Arc::from(computed.symbols));
        }
        if missing.noise_spans {
            cached.noise_spans = Some(Arc::from(computed.noise_spans));
        }
        if missing.imports {
            cached.imports = Some(Arc::from(computed.imports));
        }

        self.store_bundle_by_key(cache_key, fingerprint, &cached);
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
        let (cached, missing, hit) = self.lookup_bundle_by_key(&lex_key, fingerprint, want);
        if hit && !missing.symbols && !missing.noise_spans && !missing.imports {
            return Some(cached);
        }
        let canon_key = normalize_ast_cache_key(abs_path);
        if canon_key != lex_key {
            let (c2, m2, h2) = self.lookup_bundle_by_key(&canon_key, fingerprint, want);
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
        let (cached, missing, hit) = self.lookup_bundle_by_key(&cache_key, fingerprint, want);
        if hit && !missing.symbols && !missing.noise_spans && !missing.imports {
            Some(cached)
        } else {
            None
        }
    }

    pub fn get_symbol_index(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
    ) -> Option<Arc<SymbolSearchIndex>> {
        let lookup = |key: &Path| {
            let mut guard = self.shard_for_key(key).lock();
            let entry = guard.entries.get_mut(key)?;
            if entry.fingerprint != fingerprint {
                return None;
            }
            let index = Arc::clone(entry.search_index.as_ref()?);
            entry.last_used = self.next_clock();
            Some(index)
        };
        let lexical = lexical_ast_cache_key(abs_path);
        lookup(&lexical).or_else(|| {
            let canonical = normalize_ast_cache_key(abs_path);
            (canonical != lexical).then(|| lookup(&canonical)).flatten()
        })
    }

    pub fn put_symbol_index(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        index: Arc<SymbolSearchIndex>,
    ) {
        let key = normalize_ast_cache_key(abs_path);
        {
            let mut guard = self.shard_for_key(&key).lock();
            let Some(entry) = guard.entries.get_mut(&key) else {
                return;
            };
            if entry.fingerprint != fingerprint || entry.symbols.is_none() {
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
        let mut guard = self.shard_for_key(cache_key).lock();
        let entry = guard.entries.get_mut(cache_key)?;
        if entry.fingerprint != fingerprint {
            return None;
        }
        let source_text = entry.source_text.as_ref()?;
        let symbols = entry.symbols.as_ref()?;
        entry.last_used = now;
        Some(CachedOutlineEntry {
            source_text: Arc::clone(source_text),
            symbols: Arc::clone(symbols),
        })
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
    ) {
        let now = self.next_clock();
        {
            let mut guard = self.shard_for_key(&cache_key).lock();
            let old_bytes = guard
                .entries
                .get(&cache_key)
                .map(|e| e.approx_bytes)
                .unwrap_or(0);
            let entry = guard
                .entries
                .entry(cache_key)
                .or_insert_with(|| AstCacheEntry {
                    fingerprint,
                    source_text: None,
                    symbols: None,
                    search_index: None,
                    noise_spans: None,
                    imports: None,
                    approx_bytes: 0,
                    last_used: now,
                });
            if entry.fingerprint != fingerprint {
                entry.fingerprint = fingerprint;
                entry.search_index = None;
                entry.noise_spans = None;
                entry.imports = None;
            }
            entry.source_text = Some(source_text);
            entry.symbols = Some(symbols);
            entry.last_used = now;
            let new_bytes = estimate_entry_bytes(entry);
            entry.approx_bytes = new_bytes;
            self.adjust_total_bytes(old_bytes, new_bytes);
        }
        self.evict_if_over_cap();
    }

    /// Inserts or updates a cached `(source_text, symbols)` pair for `quick_outline`.
    pub fn put_outline(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        source_text: Arc<str>,
        symbols: Arc<[OutlineSymbol]>,
    ) {
        let cache_key = normalize_ast_cache_key(abs_path);
        self.put_outline_by_key(cache_key, fingerprint, source_text, symbols);
    }

    /// Zero-syscall insert of `(source_text, symbols)` when `abs_path` is already canonical.
    pub fn put_outline_canonical(
        &self,
        abs_path: &Path,
        fingerprint: FileFingerprint,
        source_text: Arc<str>,
        symbols: Arc<[OutlineSymbol]>,
    ) {
        let cache_key = lexical_ast_cache_key(abs_path);
        self.put_outline_by_key(cache_key, fingerprint, source_text, symbols);
    }

    fn remove_by_key(&self, cache_key: &Path) {
        let mut guard = self.shard_for_key(cache_key).lock();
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
    let sym_bytes = entry.symbols.as_ref().map_or(0, |v| count_symbols(v) * 160);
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
    text_bytes + sym_bytes + noise_bytes + imp_bytes + index_bytes + 128
}

fn count_symbols(syms: &[OutlineSymbol]) -> usize {
    syms.iter().map(|s| 1 + count_symbols(&s.children)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AstBundle, NoiseKind};
    use std::sync::atomic::{AtomicUsize, Ordering};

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
            detail: None,
            fields: Vec::new(),
            children: Vec::new(),
        }
    }

    #[test]
    fn lru_eviction_reclaims_least_recently_used_entries_past_budget() {
        // Each entry with 600 B text + 1 symbol (160 B) + 128 B overhead = 888 B.
        // Budget of 2,400 B fits 2 entries (1,776 B), overflows on the 3rd (2,664 B -> evicts to <= 1,800 B).
        let cache = FileAstCache::new(2_400);
        let fp = FileFingerprint {
            len: 600,
            mtime_ns: 100,
        };
        let payload: Arc<str> = Arc::from("x".repeat(600));

        let path_a = PathBuf::from("/virtual/lru/a.rs");
        let path_b = PathBuf::from("/virtual/lru/b.rs");
        let path_c = PathBuf::from("/virtual/lru/c.rs");

        cache.put_outline(
            &path_a,
            fp,
            Arc::clone(&payload),
            Arc::from([sample_symbol("a")]),
        );
        cache.put_outline(
            &path_b,
            fp,
            Arc::clone(&payload),
            Arc::from([sample_symbol("b")]),
        );
        // Touch A so B becomes the least-recently-used entry.
        assert!(cache.get_outline(&path_a, fp).is_some());

        // Inserting C pushes total bytes over budget; LRU eviction must drop B while keeping A & C.
        cache.put_outline(
            &path_c,
            fp,
            Arc::clone(&payload),
            Arc::from([sample_symbol("c")]),
        );

        assert!(
            cache.approx_bytes() <= 2_400,
            "cache bytes {} must stay within budget",
            cache.approx_bytes()
        );
        assert!(
            cache.get_outline(&path_b, fp).is_none(),
            "oldest entry B must be evicted"
        );
        assert!(
            cache.get_outline(&path_a, fp).is_some(),
            "recently touched A must remain"
        );
        assert!(
            cache.get_outline(&path_c, fp).is_some(),
            "newest entry C must remain"
        );
    }

    #[test]
    fn fingerprint_change_invalidates_stale_outline_and_bundle_and_caches_partial_slices() {
        let cache = FileAstCache::new(1024 * 1024);
        let analyzer = CountingAnalyzer::new();
        let path = PathBuf::from("/virtual/fp/sample.rs");
        let fp1 = FileFingerprint {
            len: 10,
            mtime_ns: 1000,
        };
        let fp2 = FileFingerprint {
            len: 20,
            mtime_ns: 2000,
        };

        // Populate outline with fp1.
        cache.put_outline(
            &path,
            fp1,
            Arc::from("fn v1() {}"),
            Arc::from([sample_symbol("v1")]),
        );
        assert!(cache.get_outline(&path, fp1).is_some());
        assert!(cache.get_outline(&path, fp2).is_none());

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

        // Repeat same request under fp1 -> 100% cache hit (0 extra parses).
        let _ = cache.get_or_compute_bundle(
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

        // Fingerprint changes to fp2 -> recomputes requested slices and discards stale outline text.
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
        assert!(
            cache.get_outline(&path, fp2).is_none(),
            "source_text from fp1 must be cleared on fingerprint mismatch"
        );
    }

    #[test]
    fn path_key_normalization_matches_across_formats_case_and_deleted_files() {
        let dir = std::env::temp_dir().join(format!(
            "agy-ast-cache-norm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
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

        if cfg!(windows) {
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
        }

        // Delete file first, then invalidate via alternate/non-canonical path: must still evict!
        std::fs::remove_file(&file).expect("remove file");
        let invalidate_arg = if cfg!(windows) {
            PathBuf::from(
                file.to_string_lossy()
                    .replace('\\', "/")
                    .to_ascii_lowercase(),
            )
        } else {
            messy_path
        };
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
                if !cfg!(windows) {
                    return Ok(());
                }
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
