//! AST-backed enclosing symbol annotation and comment/string noise filtering.

pub mod ast_filter;
pub mod enclosing;

use crate::decode::decode_bytes_for_search;
use agyrs_core::encoding::{RequestedEncoding, normalize_crlf_cow};
use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, AstBundleRequest, NoiseSpan};
use enclosing::{
    IndexedOutlineSymbol, extract_indexed_symbols_from_source, flatten_outline_symbols,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Returns the sorted slice of noise spans belonging to 1-based `line_num` in O(log S) time.
#[inline]
pub(crate) fn line_noise_slice(spans: &[NoiseSpan], line_num: usize) -> &[NoiseSpan] {
    if spans.is_empty() {
        return &[];
    }
    let start = spans.partition_point(|s| s.line < line_num);
    if start >= spans.len() || spans[start].line != line_num {
        return &[];
    }
    let mut end = start + 1;
    while end < spans.len() && spans[end].line == line_num {
        end += 1;
    }
    &spans[start..end]
}

fn filter_non_empty_noise(spans: Vec<NoiseSpan>) -> Vec<NoiseSpan> {
    let mut out: Vec<NoiseSpan> = spans
        .into_iter()
        .filter(|s| s.start_byte < s.end_byte)
        .collect();
    out.sort_unstable_by_key(|s| (s.line, s.start_byte, s.end_byte));
    out
}

/// Per-file lazy AST cache sharing a single disk read & text decode across noise filtering and enclosing symbols.
pub(crate) struct AstFileEntry {
    init_lock: Mutex<()>,
    workspace_engine: Option<&'static WorkspaceEngine>,
    fingerprint: OnceLock<Option<FileFingerprint>>,
    source: OnceLock<Option<Arc<str>>>,
    noise: OnceLock<Arc<[NoiseSpan]>>,
    symbols: OnceLock<Option<Arc<[IndexedOutlineSymbol]>>>,
}

impl AstFileEntry {
    fn new(workspace_engine: Option<&'static WorkspaceEngine>) -> Self {
        Self {
            init_lock: Mutex::new(()),
            workspace_engine,
            fingerprint: OnceLock::new(),
            source: OnceLock::new(),
            noise: OnceLock::new(),
            symbols: OnceLock::new(),
        }
    }

    pub(crate) fn seed_source_arc(&self, source: Arc<str>) {
        let _ = self.source.set(Some(source));
    }

    pub(crate) fn seed_fingerprint(&self, fp: FileFingerprint) {
        let _ = self.fingerprint.set(Some(fp));
    }

    fn resolve_fingerprint(&self, abs_path: &Path) -> Option<FileFingerprint> {
        *self
            .fingerprint
            .get_or_init(|| FileFingerprint::from_path(abs_path))
    }

    fn use_persistent_ast_cache(&self, encoding: RequestedEncoding) -> bool {
        self.workspace_engine.is_some()
            && matches!(encoding, RequestedEncoding::Auto | RequestedEncoding::Utf8)
    }

    fn source(
        &self,
        abs_path: &Path,
        encoding: RequestedEncoding,
        analyzer: &dyn AstAnalyzer,
    ) -> Option<&str> {
        self.source
            .get_or_init(|| {
                if !analyzer.is_supported_path(abs_path) {
                    return None;
                }
                let mut file = std::fs::File::open(abs_path).ok()?;
                let meta = file.metadata().ok()?;
                if !meta.is_file() {
                    return None;
                }
                let fp = FileFingerprint::from_metadata(&meta);
                let cap = usize::try_from(meta.len())
                    .unwrap_or(0)
                    .min(16 * 1024 * 1024);
                let mut raw_bytes = Vec::with_capacity(cap.saturating_add(1));
                std::io::Read::read_to_end(&mut file, &mut raw_bytes).ok()?;
                let decoded =
                    decode_bytes_for_search(&raw_bytes, &abs_path.display().to_string(), encoding)
                        .ok()
                        .flatten()
                        .map(|cow| Arc::from(cow.as_ref()))?;
                let _ = self.fingerprint.set(Some(fp));
                Some(decoded)
            })
            .as_deref()
    }

    fn load_artifacts(
        &self,
        abs_path: &Path,
        encoding: RequestedEncoding,
        analyzer: &dyn AstAnalyzer,
        want_noise: bool,
        want_symbols: bool,
    ) {
        if (!want_noise || self.noise.get().is_some())
            && (!want_symbols || self.symbols.get().is_some())
        {
            return;
        }
        let _guard = self.init_lock.lock();
        let mut need_noise = want_noise && self.noise.get().is_none();
        let mut need_symbols = want_symbols && self.symbols.get().is_none();
        if !need_noise && !need_symbols {
            return;
        }
        // Fast path: hit persistent `FileAstCache` BEFORE loading or CRLF-normalizing source text.
        // Only probe `FileFingerprint::from_path` without seeding `self.fingerprint` unless the
        // cache fully satisfies the request, so fallback disk reads bind `(fp, bytes)` from one handle.
        if self.use_persistent_ast_cache(encoding)
            && let Some(engine) = self.workspace_engine
        {
            let probe_fp = self
                .fingerprint
                .get()
                .copied()
                .flatten()
                .or_else(|| FileFingerprint::from_path(abs_path));
            if let Some(fp) = probe_fp
                && let Some(cached) = engine.ast_cache().get_cached_bundle(
                    abs_path,
                    fp,
                    AstBundleRequest {
                        symbols: need_symbols,
                        noise_spans: need_noise,
                        imports: false,
                    },
                )
            {
                if need_noise && let Some(spans) = cached.noise_spans {
                    let _ = self.noise.set(spans);
                    need_noise = false;
                }
                if need_symbols && let Some(syms) = cached.symbols.as_deref() {
                    let _ = self
                        .symbols
                        .set(Some(Arc::from(flatten_outline_symbols(syms))));
                    need_symbols = false;
                }
                if !need_noise && !need_symbols {
                    let _ = self.fingerprint.set(Some(fp));
                    return;
                }
            }
        }

        let Some(src) = self.source(abs_path, encoding, analyzer) else {
            if need_noise {
                let _ = self.noise.set(Arc::from([]));
            }
            if need_symbols {
                let _ = self.symbols.set(None);
            }
            return;
        };

        if self.use_persistent_ast_cache(encoding)
            && let Some(engine) = self.workspace_engine
            && let Some(fp) = self.resolve_fingerprint(abs_path)
        {
            let norm = normalize_crlf_cow(src);
            let cached = engine.ast_cache().get_or_compute_bundle(
                abs_path,
                fp,
                &norm,
                analyzer,
                AstBundleRequest {
                    symbols: need_symbols,
                    noise_spans: need_noise,
                    imports: false,
                },
            );
            if need_noise && let Some(spans) = cached.noise_spans {
                let _ = self.noise.set(spans);
                need_noise = false;
            }
            if need_symbols && let Some(syms) = cached.symbols.as_deref() {
                let _ = self
                    .symbols
                    .set(Some(Arc::from(flatten_outline_symbols(syms))));
                need_symbols = false;
            }
        }

        match (need_noise, need_symbols) {
            (true, true) => {
                let bundle = analyzer.analyze_bundle(
                    abs_path,
                    src,
                    AstBundleRequest {
                        symbols: true,
                        noise_spans: true,
                        imports: false,
                    },
                );
                let _ = self
                    .noise
                    .set(Arc::from(filter_non_empty_noise(bundle.noise_spans)));
                let _ = self
                    .symbols
                    .set(Some(Arc::from(flatten_outline_symbols(&bundle.symbols))));
            }
            (true, false) => {
                let spans = analyzer.extract_noise_spans(abs_path, src);
                let _ = self.noise.set(Arc::from(filter_non_empty_noise(spans)));
            }
            (false, true) => {
                let indexed = extract_indexed_symbols_from_source(abs_path, src, analyzer);
                let _ = self.symbols.set(Some(Arc::from(indexed)));
            }
            (false, false) => {}
        }
    }

    pub(crate) fn prefetch_noise_and_symbols(
        &self,
        abs_path: &Path,
        encoding: RequestedEncoding,
        analyzer: &dyn AstAnalyzer,
    ) {
        self.load_artifacts(abs_path, encoding, analyzer, true, true);
    }

    pub(crate) fn noise_spans(
        &self,
        abs_path: &Path,
        encoding: RequestedEncoding,
        analyzer: &dyn AstAnalyzer,
    ) -> Arc<[NoiseSpan]> {
        self.load_artifacts(abs_path, encoding, analyzer, true, false);
        self.noise
            .get()
            .map(Arc::clone)
            .unwrap_or_else(|| Arc::from([]))
    }

    pub(crate) fn symbols(
        &self,
        abs_path: &Path,
        encoding: RequestedEncoding,
        analyzer: &dyn AstAnalyzer,
    ) -> Option<Arc<[IndexedOutlineSymbol]>> {
        self.load_artifacts(abs_path, encoding, analyzer, false, true);
        self.symbols.get().cloned().flatten()
    }
}

type AstFileMap = HashMap<(PathBuf, RequestedEncoding), Arc<AstFileEntry>>;

#[derive(Clone, Default)]
pub struct AstCaches {
    files: Arc<Mutex<AstFileMap>>,
    workspace_engine: Option<&'static WorkspaceEngine>,
}

impl AstCaches {
    pub(crate) fn file_cache(&self) -> Option<&agyrs_core::workspace::FileAstCache> {
        self.workspace_engine.map(WorkspaceEngine::ast_cache)
    }

    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_workspace_engine(workspace_engine: Option<&'static WorkspaceEngine>) -> Self {
        Self {
            files: Arc::new(Mutex::new(HashMap::new())),
            workspace_engine,
        }
    }

    pub(crate) fn seed_source(&self, abs_path: &Path, encoding: RequestedEncoding, source: &str) {
        self.entry(abs_path, encoding)
            .seed_source_arc(Arc::from(source));
    }

    pub(crate) fn seed_arc_and_fingerprint(
        &self,
        abs_path: &Path,
        encoding: RequestedEncoding,
        fp: FileFingerprint,
        source: Arc<str>,
    ) {
        let entry = self.entry(abs_path, encoding);
        entry.seed_fingerprint(fp);
        entry.seed_source_arc(source);
    }

    pub(crate) fn entry(&self, abs_path: &Path, encoding: RequestedEncoding) -> Arc<AstFileEntry> {
        let key = (abs_path.to_path_buf(), encoding);
        let mut guard = self.files.lock();
        let engine = self.workspace_engine;
        Arc::clone(
            guard
                .entry(key)
                .or_insert_with(|| Arc::new(AstFileEntry::new(engine))),
        )
    }
}
