//! AST-backed enclosing symbol annotation and comment/string noise filtering.

pub mod ast_filter;
pub mod enclosing;
mod forwarder;
pub(crate) mod method_scope;

use crate::decode::{SearchBom, decode_bytes_for_search, read_after_stat};
use crate::parse::types::{DIR_SEARCH_MAX_FILE_BYTES, SearchQuery};
use agyrs_core::encoding::{RequestedEncoding, normalize_crlf_cow};
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint, RepoHandle, WorkspaceEngine};
use agyrs_core::{AstAnalyzer, AstBundleRequest, NoiseKind, NoiseSpan};
use enclosing::{
    IndexedOutlineSymbol, extract_indexed_symbols_from_source, flatten_outline_symbols,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Coalesce excluded spans once per matched line. Multiline statistics can
/// carry many separate hits on the same line, in source order.
#[derive(Default)]
struct LineNoise {
    line: Option<usize>,
    ranges: Vec<std::ops::Range<usize>>,
}

impl LineNoise {
    fn select(&mut self, spans: &[NoiseSpan], line: usize, query: &SearchQuery) {
        if self.line == Some(line) {
            return;
        }
        self.line = Some(line);
        self.ranges.clear();
        let first = spans.partition_point(|s| s.line < line);
        for span in spans[first..].iter().take_while(|s| s.line == line) {
            let excluded = match span.kind {
                NoiseKind::Comment => query.exclude_comments,
                NoiseKind::StringLiteral => query.exclude_strings,
            };
            if !excluded || span.start_byte >= span.end_byte {
                continue;
            }
            if let Some(last) = self.ranges.last_mut()
                && span.start_byte <= last.end
            {
                last.end = last.end.max(span.end_byte);
            } else {
                self.ranges.push(span.start_byte..span.end_byte);
            }
        }
    }

    fn covers(&self, start: usize, end: usize) -> bool {
        // A zero-width hit exactly at a range's end is outside it.
        let i = self.ranges.partition_point(|r| r.end <= start);
        self.ranges
            .get(i)
            .is_some_and(|r| r.start <= start && end <= r.end)
    }
}

fn filter_non_empty_noise(spans: Vec<NoiseSpan>) -> Vec<NoiseSpan> {
    let mut out: Vec<NoiseSpan> = spans
        .into_iter()
        .filter(|s| s.start_byte < s.end_byte)
        .collect();
    out.sort_unstable_by_key(|s| (s.line, s.start_byte, s.end_byte));
    out
}

#[derive(Clone, Copy)]
pub(crate) struct AstSourceVersion {
    pub(crate) fingerprint: FileFingerprint,
    pub(crate) token: u64,
    pub(crate) stamp: FileChangeStamp,
    pub(crate) bom: SearchBom,
}

#[derive(Clone)]
pub(crate) struct AstSource {
    pub(crate) text: Arc<str>,
    version: Option<AstSourceVersion>,
}

impl AstSource {
    fn matches(&self, text: &Arc<str>, version: Option<AstSourceVersion>) -> bool {
        // Tokens order publication, not content. Separate reads of the same version
        // can share a parse, but equal metadata alone cannot identify a snapshot.
        let identity = |v: AstSourceVersion| (v.fingerprint, v.stamp, v.bom);
        self.version.map(identity) == version.map(identity)
            && (Arc::ptr_eq(&self.text, text) || self.text == *text)
    }
}

/// Per-file lazy AST cache sharing a single disk read & text decode across noise filtering and enclosing symbols.
pub(crate) struct AstFileEntry {
    init_lock: Mutex<()>,
    workspace_engine: Option<&'static WorkspaceEngine>,
    source: OnceLock<Option<AstSource>>,
    noise: OnceLock<Arc<[NoiseSpan]>>,
    symbols: OnceLock<Option<Arc<[IndexedOutlineSymbol]>>>,
}

impl AstFileEntry {
    pub(crate) fn snapshot(&self) -> Option<AstSource> {
        self.source.get().cloned().flatten()
    }

    fn seeded(
        engine: Option<&'static WorkspaceEngine>,
        text: Arc<str>,
        version: Option<AstSourceVersion>,
    ) -> Self {
        Self {
            source: OnceLock::from(Some(AstSource { text, version })),
            ..Self::new(engine)
        }
    }

    fn new(workspace_engine: Option<&'static WorkspaceEngine>) -> Self {
        Self {
            init_lock: Mutex::new(()),
            workspace_engine,
            source: OnceLock::new(),
            noise: OnceLock::new(),
            symbols: OnceLock::new(),
        }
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
    ) -> Option<&AstSource> {
        self.source
            .get_or_init(|| {
                if !analyzer.is_supported_path(abs_path) {
                    return None;
                }
                // Explicit single-file scans already pin their (possibly larger)
                // decoded snapshot. Never reread an unseeded path without a cap.
                let token = self.workspace_engine.map(|e| e.ast_cache().read_token());
                let file = std::fs::File::open(abs_path).ok()?;
                let meta = file.metadata().ok()?;
                if !meta.is_file() || meta.len() > DIR_SEARCH_MAX_FILE_BYTES as u64 {
                    return None;
                }
                let stamped = token.map(|token| (token, FileChangeStamp::capture(&file)));
                let raw_bytes =
                    read_after_stat(file, meta.len() as usize, DIR_SEARCH_MAX_FILE_BYTES)
                        .ok()??;
                let decoded =
                    decode_bytes_for_search(&raw_bytes, &abs_path.display().to_string(), encoding)
                        .ok()
                        .flatten()
                        .map(|cow| Arc::from(cow.as_ref()))?;
                Some(AstSource {
                    text: decoded,
                    version: stamped.map(|(token, stamp)| AstSourceVersion {
                        fingerprint: FileFingerprint::from_metadata(&meta),
                        token,
                        stamp,
                        bom: SearchBom::detect(&raw_bytes),
                    }),
                })
            })
            .as_ref()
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
        // Even unseeded lookups need the source revision before reusing a bundle.
        let source = self.source(abs_path, encoding, analyzer);
        let _guard = self.init_lock.lock();
        let mut need_noise = want_noise && self.noise.get().is_none();
        let mut need_symbols = want_symbols && self.symbols.get().is_none();
        if !need_noise && !need_symbols {
            return;
        }
        let Some(source) = source else {
            if need_noise {
                let _ = self.noise.set(Arc::from([]));
            }
            if need_symbols {
                let _ = self.symbols.set(None);
            }
            return;
        };
        let src = source.text.as_ref();

        if self.use_persistent_ast_cache(encoding)
            && let Some(engine) = self.workspace_engine
            && let Some(version) = source.version
        {
            let norm = normalize_crlf_cow(src);
            let cached = engine.ast_cache().get_or_compute_bundle_for_read(
                abs_path,
                version.fingerprint,
                &norm,
                analyzer,
                AstBundleRequest {
                    symbols: need_symbols,
                    noise_spans: need_noise,
                    imports: false,
                },
                (version.token, version.stamp),
            );
            if need_noise && let Some(spans) = cached.noise_spans {
                let _ = self.noise.set(spans);
                need_noise = false;
            }
            if need_symbols && let Some(syms) = cached.symbols.as_deref() {
                let _ = self.symbols.set(Some(Arc::from(flatten_outline_symbols(
                    syms, abs_path, src,
                ))));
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
                let _ = self.symbols.set(Some(Arc::from(flatten_outline_symbols(
                    &bundle.symbols,
                    abs_path,
                    src,
                ))));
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

pub struct AstCaches {
    // Keep each scan's selected entries pinned through filtering and the enclosing
    // postpass, even when another scan in this batch reads a newer version.
    files: Mutex<AstFileMap>,
    shared: Option<Arc<Mutex<AstFileMap>>>,
    workspace_engine: Option<&'static WorkspaceEngine>,
}

impl Default for AstCaches {
    fn default() -> Self {
        Self::with_workspace_engine(None)
    }
}

impl Clone for AstCaches {
    fn clone(&self) -> Self {
        Self {
            files: Mutex::new(self.files.lock().clone()),
            shared: self.shared.clone(),
            workspace_engine: self.workspace_engine,
        }
    }
}

impl AstCaches {
    pub(crate) fn file_cache(&self) -> Option<&agyrs_core::workspace::FileAstCache> {
        self.workspace_engine.map(WorkspaceEngine::ast_cache)
    }

    pub(crate) fn sync_tracked_path(&self, path: &Path) -> Option<Arc<RepoHandle>> {
        self.workspace_engine?.sync_tracked_path(path)
    }

    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_workspace_engine(workspace_engine: Option<&'static WorkspaceEngine>) -> Self {
        Self {
            files: Mutex::default(),
            shared: Some(Arc::default()),
            workspace_engine,
        }
    }

    pub(crate) fn isolated(&self) -> Self {
        Self {
            files: Mutex::default(),
            shared: None,
            workspace_engine: self.workspace_engine,
        }
    }

    pub(crate) fn seed_source(&self, abs_path: &Path, encoding: RequestedEncoding, source: &str) {
        self.seed(
            abs_path,
            encoding,
            AstSource {
                text: Arc::from(source),
                version: None,
            },
        );
    }

    pub(crate) fn seed_snapshot(
        &self,
        abs_path: &Path,
        encoding: RequestedEncoding,
        version: AstSourceVersion,
        source: Arc<str>,
    ) {
        self.seed(
            abs_path,
            encoding,
            AstSource {
                text: source,
                version: Some(version),
            },
        );
    }

    pub(crate) fn seed(
        &self,
        abs_path: &Path,
        encoding: RequestedEncoding,
        AstSource { text, version }: AstSource,
    ) {
        let key = (abs_path.to_path_buf(), encoding);
        let new_entry = || {
            Arc::new(AstFileEntry::seeded(
                self.workspace_engine,
                Arc::clone(&text),
                version,
            ))
        };
        // A lazy attempt visits each target once and owns its entries outright.
        let Some(shared) = &self.shared else {
            self.files.lock().insert(key, new_entry());
            return;
        };
        let candidate = Arc::clone(shared.lock().entry(key.clone()).or_insert_with(new_entry));
        // Compare separately allocated text outside the batch lock.
        let entry = if candidate
            .source
            .get()
            .and_then(Option::as_ref)
            .is_some_and(|source| source.matches(&text, version))
        {
            candidate
        } else {
            let fresh = new_entry();
            shared.lock().insert(key.clone(), Arc::clone(&fresh));
            fresh
        };
        self.files.lock().insert(key, entry);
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
