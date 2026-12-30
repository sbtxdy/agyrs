//! Hand off cold caller and dependency parses to this impact scan only.
use super::{MAX_BYTES, MAX_ENTRIES, MAX_FILE_BYTES, MAX_FILES, family, links};
use crate::dep_graph::call_cache::{function_bytes, import_bytes};
use agyrs_core::lang::FileLang;
use agyrs_core::paths::{strip_windows_verbatim, to_windows_io_path};
use agyrs_core::rev::sha256_hex;
use agyrs_core::structural::StructuralPattern;
use agyrs_core::workspace::{CachedAstBundle, RepoHandle, SourceSnapshot, WorkspaceEngine};
use agyrs_core::{
    AstAnalyzer, AstBundle, AstBundleRequest, CallFunction, CallGraphFile, ImportedModule,
    JsCallSite, JsModuleNames, JsPreview, NoiseSpan, OutlineSymbol, SkeletonMode, SymbolRangeKind,
    SyntaxCheckReport,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Skip {
    NoImports,
    InputView,
    Oversized,
    Language,
    OutsideRoot,
    Cached,
    Cancelled,
    Deadline,
    FileLimit,
    SourceLimit,
    Duplicate,
    OutsideScan,
    EstimatedCutoff,
    EntryLimit,
    SyntaxLimit,
    #[cfg(test)]
    NoCallWalk,
    #[cfg(test)]
    Digest,
}

// Keep diagnostics local to one request across all Rayon workers. No
// counters or metrics locks are present in the production build.
#[cfg(test)]
#[derive(Debug, Default)]
struct Stats {
    candidates: usize,
    reservations: usize,
    traversals: usize,
    walked_entries: usize,
    module_calls: usize,
    // Only the syntax actually stored for the consumer.
    functions: usize,
    calls: usize,
    imports: usize,
    import_bytes: usize,
    saved: usize,
    taken: usize,
    resident_bytes: usize,
    peak_bytes: usize,
    // Keep admission, post-walk rejection and identity checks separate.
    skipped: HashMap<Skip, usize>,
    discarded: HashMap<Skip, usize>,
    mismatches: HashMap<Skip, usize>,
}

#[cfg(test)]
impl Stats {
    fn skip(&mut self, reason: Skip) {
        *self.skipped.entry(reason).or_default() += 1;
    }

    fn reservation(&mut self, attempt: Option<Result<(), Skip>>) {
        match attempt {
            Some(Ok(())) => self.reservations += 1,
            Some(Err(reason)) => self.skip(reason),
            None => self.skip(Skip::NoCallWalk),
        }
    }

    fn discard(&mut self, reason: Skip) {
        *self.discarded.entry(reason).or_default() += 1;
    }

    fn unused(&self) -> usize {
        self.saved - self.taken
    }

    fn store(&mut self, syntax: &Syntax, calls: usize, bytes: usize, import_bytes: usize) {
        self.saved += 1;
        self.functions += syntax.functions.len();
        self.calls += calls;
        self.imports += syntax.imports.len();
        self.import_bytes += import_bytes;
        self.resident_bytes += bytes;
        self.peak_bytes = self.peak_bytes.max(self.resident_bytes);
    }
}

type SavedCalls = (Vec<CallFunction>, bool, Arc<[ImportedModule]>);

struct Syntax {
    digest: String,
    source_bytes: usize,
    functions: Vec<CallFunction>,
    partial: bool,
    imports: Arc<[ImportedModule]>,
}

// Include the allocation holding Syntax and the 64-byte SHA-256 hex digest.
// The path table has its own MAX_FILES cap, independent of retained syntax.
const SYNTAX_OVERHEAD: usize = size_of::<Syntax>() + 64;

fn syntax_bytes(functions: &Vec<CallFunction>, import_bytes: usize) -> usize {
    SYNTAX_OVERHEAD
        + function_bytes(functions)
        + (functions.capacity() - functions.len()) * size_of::<CallFunction>()
        + import_bytes
}

// The dependency cache may process test importers and other files in separate
// parallel passes. An early completion in either pass says nothing about its
// position in the subsequent trace. Estimate the prefix from completed work,
// never from in-flight reservations. A bad estimate only loses a cache hit.
enum Slot {
    Candidate(u64),
    Reserved(Option<Box<Syntax>>),
}

#[derive(Default)]
struct Pending {
    files: HashMap<PathBuf, Slot>,
    restrict_to_plan: bool,
    reserved: usize,
    source_bytes: usize,
    measured_bytes: usize,
    entries: usize,
    syntax_bytes: usize,
}

impl Pending {
    fn plan(repo: &RepoHandle, language: FileLang, start: &Path) -> Self {
        let mut inputs: Vec<_> = {
            let state = repo.read_state();
            if !state.has_healthy_catalog()
                || state.skipped_errors != 0
                || state.unreachable_dirs != 0
            {
                return Self::default();
            }
            state
                .files
                .iter()
                .filter(|file| family(&file.abs_path) == Some(language))
                .take(MAX_FILES)
                .filter(|file| file.fingerprint.len <= MAX_FILE_BYTES)
                .map(|file| {
                    (
                        to_windows_io_path(&file.abs_path).into_owned(),
                        file.text
                            .as_ref()
                            .map_or(file.fingerprint.len, |s| s.len() as u64),
                    )
                })
                .collect()
        };
        // Match the single-root, single-language ScanOptions used by impact:
        // cap catalog membership first, then promote only an admitted start.
        inputs.sort_unstable_by(|(a, _), (b, _)| (a != start, a).cmp(&(b != start, b)));
        let mut prefix = 0;
        let files = inputs
            .into_iter()
            .map(|(path, bytes)| {
                let slot = Slot::Candidate(prefix);
                prefix += bytes;
                (path, slot)
            })
            .collect();
        Self {
            files,
            restrict_to_plan: true,
            ..Self::default()
        }
    }

    // A slot remains reserved even after rejection or consumption. Source,
    // traversal and retained syntax limits are cumulative and independent.
    fn reserve(&mut self, path: &Path, bytes: usize) -> Result<(), Skip> {
        if self.reserved >= MAX_FILES {
            return Err(Skip::FileLimit);
        }
        if bytes > MAX_BYTES - self.source_bytes {
            return Err(Skip::SourceLimit);
        }
        if self.entries >= MAX_ENTRIES {
            return Err(Skip::EntryLimit);
        }
        // A large result can miss while a later one still fits. Only stop
        // when even a file with no functions and no imports cannot fit.
        if MAX_BYTES - self.syntax_bytes < SYNTAX_OVERHEAD + import_bytes(&[]) {
            return Err(Skip::SyntaxLimit);
        }
        let slot = if self.restrict_to_plan {
            self.files.get_mut(path).ok_or(Skip::OutsideScan)?
        } else {
            self.files
                .entry(path.to_owned())
                .or_insert(Slot::Candidate(0))
        };
        let Slot::Candidate(prefix) = *slot else {
            return Err(Skip::Duplicate);
        };
        // Project completed entries per byte onto the catalog prefix. No
        // estimate can admit a file into the graph or override a hard limit.
        if prefix > (MAX_BYTES - bytes) as u64
            || prefix * self.entries as u64 > self.measured_bytes as u64 * MAX_ENTRIES as u64
        {
            return Err(Skip::EstimatedCutoff);
        }
        *slot = Slot::Reserved(None);
        self.reserved += 1;
        self.source_bytes += bytes;
        Ok(())
    }

    // The cost of a call walk is known only when it returns. Charge even a
    // discarded walk and close admission on overflow, including concurrent ones.
    fn charge(&mut self, count: usize, bytes: usize, source_bytes: usize) -> Result<(), Skip> {
        self.measured_bytes += source_bytes;
        if count > MAX_ENTRIES - self.entries {
            self.entries = MAX_ENTRIES;
            return Err(Skip::EntryLimit);
        }
        self.entries += count;
        // Grouped imports can expand a short source into very long paths.
        // Bound retained syntax independently from input bytes and traversal.
        if bytes > MAX_BYTES - self.syntax_bytes {
            return Err(Skip::SyntaxLimit);
        }
        self.syntax_bytes += bytes;
        Ok(())
    }
}

pub(crate) struct ImpactAnalyzer<'a> {
    inner: &'a dyn AstAnalyzer,
    language: FileLang,
    start: PathBuf,
    engine: &'a WorkspaceEngine,
    root: &'a Path,
    deadline: Instant,
    request: &'a tokio::sync::oneshot::Sender<()>,
    pending: OnceLock<Result<PendingCalls, Skip>>,
    #[cfg(test)]
    stats: Arc<Mutex<Stats>>,
}

impl<'a> ImpactAnalyzer<'a> {
    pub(crate) fn for_target(
        inner: &'a dyn AstAnalyzer,
        engine: Option<&'a WorkspaceEngine>,
        root: &'a Path,
        target: &Path,
        deadline: Instant,
        request: &'a tokio::sync::oneshot::Sender<()>,
    ) -> Option<Self> {
        inner.call_graph_abi()?;
        let start = to_windows_io_path(&root.join(target)).into_owned();
        if agyrs_core::lang::missing_grammar(inner, &start).is_some() {
            return None;
        }
        Some(Self {
            inner,
            language: family(target)?,
            start,
            engine: engine?,
            root,
            deadline,
            request,
            pending: OnceLock::new(),
            #[cfg(test)]
            stats: Arc::default(),
        })
    }

    // Text ranking only borrows an existing repo. Wait until a real bundle
    // miss, after the caller scan has registered the root, to probe once.
    fn cold(&self) -> Result<PendingCalls, Skip> {
        let repo = self
            .engine
            .get_tracked_repo(self.root)
            .ok_or(Skip::OutsideRoot)?;
        if repo.root() != self.root {
            return Err(Skip::OutsideRoot);
        }
        if repo
            .dep_graph_extension(links::LinkCache::default)
            .has_root()
            || repo.has_trace_cache()
        {
            return Err(Skip::Cached);
        }
        Ok(PendingCalls {
            state: Mutex::new(Pending::plan(&repo, self.language, &self.start)),
            #[cfg(test)]
            stats: Arc::clone(&self.stats),
        })
    }

    fn active(&self) -> Result<(), Skip> {
        if self.request.is_closed() {
            return Err(Skip::Cancelled);
        }
        // Use the same headroom as disk publication for mandatory work.
        if self.deadline.saturating_duration_since(Instant::now()) <= super::OPTIONAL_WORK_MARGIN {
            return Err(Skip::Deadline);
        }
        Ok(())
    }

    fn eligible(
        &self,
        path: &Path,
        source: &str,
        req: AstBundleRequest,
        file_bytes: u64,
    ) -> Result<&PendingCalls, Skip> {
        if !req.imports {
            return Err(Skip::NoImports);
        }
        // Normalized or decoded bytes need not match trace's input. A length
        // match alone never authorizes reuse: take checks the live digest.
        if file_bytes != source.len() as u64 || source.starts_with('\u{feff}') {
            return Err(Skip::InputView);
        }
        if file_bytes > MAX_FILE_BYTES {
            return Err(Skip::Oversized);
        }
        if family(path) != Some(self.language) {
            return Err(Skip::Language);
        }
        self.active()?;
        if !(path.starts_with(self.root)
            || strip_windows_verbatim(path.to_owned()).starts_with(self.root))
        {
            return Err(Skip::OutsideRoot);
        }
        self.pending
            .get_or_init(|| self.cold())
            .as_ref()
            .map_err(|&why| why)
    }

    pub(crate) fn pending(&self) -> Option<&PendingCalls> {
        self.pending.get()?.as_ref().ok()
    }
}

#[derive(Default)]
pub(crate) struct PendingCalls {
    state: Mutex<Pending>,
    #[cfg(test)]
    stats: Arc<Mutex<Stats>>,
}

impl PendingCalls {
    // A reservation alone cannot supply calls. The live digest is still
    // checked by take before any saved syntax is used.
    pub(super) fn has_saved(&self, path: &Path) -> bool {
        matches!(
            self.state.lock().files.get(path),
            Some(Slot::Reserved(Some(_)))
        )
    }

    pub(super) fn release_unused(&self) {
        // No more reservations once scanning finishes, even on a fallback
        // walk. Drop speculative results outside the lock before linking.
        let unused = {
            let mut state = self.state.lock();
            state.restrict_to_plan = true;
            #[cfg(test)]
            {
                self.stats.lock().resident_bytes = 0;
            }
            std::mem::take(&mut state.files)
        };
        drop(unused);
    }

    // Trace supplies its full digest after checking the live file and caches.
    // A bundle may have seen normalized line endings or an older version.
    pub(super) fn take(
        &self,
        path: &Path,
        source_bytes: usize,
        digest: &str,
    ) -> Option<SavedCalls> {
        let syntax = {
            let mut state = self.state.lock();
            let Slot::Reserved(slot) = state.files.get_mut(path)? else {
                return None;
            };
            let syntax = slot.take()?;
            #[cfg(test)]
            {
                self.stats.lock().resident_bytes -=
                    syntax_bytes(&syntax.functions, import_bytes(&syntax.imports));
            }
            syntax
        };
        if syntax.source_bytes != source_bytes || syntax.digest != digest {
            #[cfg(test)]
            {
                let reason = if syntax.source_bytes != source_bytes {
                    Skip::InputView
                } else {
                    Skip::Digest
                };
                *self.stats.lock().mismatches.entry(reason).or_default() += 1;
            }
            return None;
        }
        #[cfg(test)]
        {
            self.stats.lock().taken += 1;
        }
        Some((syntax.functions, syntax.partial, syntax.imports))
    }
}

// Only cache misses are intercepted. Forward even methods with defaults:
// providers can override them independently (including the two cache ABIs).
macro_rules! forward {
    ($(fn $name:ident $(<$lt:lifetime>)? ($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $name $(<$lt>)? (&self, $($arg: $ty),*) -> $ret {
            self.inner.$name($($arg),*)
        })*
    };
}

impl ImpactAnalyzer<'_> {
    fn share_bundle(
        &self,
        path: &Path,
        source: &str,
        req: AstBundleRequest,
        file_bytes: u64,
        snapshot: Option<&SourceSnapshot<'_>>,
    ) -> CachedAstBundle {
        #[cfg(test)]
        {
            self.stats.lock().candidates += 1;
        }
        let fallback = || match snapshot {
            Some(file) => self.inner.analyze_source_imports(file),
            None => self
                .inner
                .analyze_shared_bundle(path, source, req, file_bytes),
        };
        let eligible = if snapshot.is_some_and(|file| !file.is_plain_utf8()) {
            Err(Skip::InputView)
        } else {
            self.eligible(path, source, req, file_bytes)
        };
        let pending = match eligible {
            Ok(pending) => pending,
            Err(_reason) => {
                #[cfg(test)]
                self.stats.lock().skip(_reason);
                return fallback();
            }
        };
        let key = to_windows_io_path(path);
        #[cfg(test)]
        let attempt = std::cell::Cell::new(None);
        let reserve = || {
            let mut state = pending.state.lock();
            let result = self
                .active()
                .and_then(|()| state.reserve(&key, source.len()));
            #[cfg(test)]
            attempt.set(Some(result));
            result.is_ok()
        };
        // Only the provider can certify an import slice for both views.
        // The reservation, charge and digest always describe the raw walk.
        let result = if snapshot.is_some_and(|file| file.normalized().len() != source.len()) {
            self.inner
                .analyze_crlf_imports_with_calls(path, source, &reserve)
        } else {
            Some(
                self.inner
                    .analyze_bundle_with_calls(path, source, req, &reserve),
            )
        };
        #[cfg(test)]
        self.stats.lock().reservation(attempt.get());
        let Some((bundle, graph)) = result else {
            return fallback();
        };
        let bundle = bundle.into_shared(req);
        let (Some(graph), Some(imports)) = (graph, &bundle.imports) else {
            return bundle;
        };
        // Only the call traversal is speculative. Count even module-level
        // commands that trace discards. The required imports are shared with
        // the dependency cache and charged in full against the syntax budget.
        let calls = graph.functions.iter().map(|f| f.calls.len()).sum::<usize>();
        let entries = graph.functions.len() + calls + graph.module_calls.len();
        let import_bytes = import_bytes(imports);
        let bytes = syntax_bytes(&graph.functions, import_bytes);
        #[cfg(test)]
        {
            let mut stats = self.stats.lock();
            stats.traversals += 1;
            stats.walked_entries += entries;
            stats.module_calls += graph.module_calls.len();
        }
        drop(graph.module_calls);
        if let Err(_reason) = pending
            .state
            .lock()
            .charge(entries, bytes, source.len())
            .and_then(|()| self.active())
        {
            #[cfg(test)]
            self.stats.lock().discard(_reason);
            return bundle;
        }
        let syntax = Box::new(Syntax {
            digest: sha256_hex(source.as_bytes()),
            source_bytes: source.len(),
            functions: graph.functions,
            partial: graph.partial,
            imports: Arc::clone(imports),
        });
        if let Some(Slot::Reserved(slot @ None)) = pending.state.lock().files.get_mut(key.as_ref())
        {
            match self.active() {
                Ok(()) => {
                    #[cfg(test)]
                    self.stats.lock().store(&syntax, calls, bytes, import_bytes);
                    *slot = Some(syntax);
                }
                Err(_why) => {
                    #[cfg(test)]
                    self.stats.lock().discard(_why);
                }
            }
        }
        bundle
    }
}

impl AstAnalyzer for ImpactAnalyzer<'_> {
    fn analyze_shared_bundle(
        &self,
        path: &Path,
        source: &str,
        req: AstBundleRequest,
        file_bytes: u64,
    ) -> CachedAstBundle {
        self.share_bundle(path, source, req, file_bytes, None)
    }

    fn analyze_source_imports(&self, source: &SourceSnapshot<'_>) -> CachedAstBundle {
        self.share_bundle(
            source.path(),
            source.raw(),
            AstBundleRequest::IMPORTS,
            source.version().0.len,
            Some(source),
        )
    }

    forward! {
        fn analyze_crlf_imports_with_calls(path: &Path, raw: &str, reserve: &dyn Fn() -> bool)
            -> Option<(AstBundle, Option<CallGraphFile>)>;
        fn call_graph_abi() -> Option<&'static str>;
        fn snapshot_abi() -> Option<&'static str>;
        fn is_supported_path(path: &Path) -> bool;
        fn extract_symbols(path: &Path, lines: &[&str]) -> Vec<OutlineSymbol>;
        fn extract_call_graph(path: &Path, source: &str) -> Option<CallGraphFile>;
        fn js_call_sites(path: &Path, source: &str) -> Option<Vec<JsCallSite>>;
        fn js_module_names<'a>(path: &Path, source: &'a str) -> Option<JsModuleNames<'a>>;
        fn js_preview<'a>(path: &Path, source: &'a str, with_calls: bool) -> Option<JsPreview<'a>>;
        fn extract_calls_and_imports(path: &Path, source: &str)
            -> Option<(CallGraphFile, Vec<ImportedModule>)>;
        fn compile_ast(language: &str, pattern: &str) -> Result<Box<dyn StructuralPattern>, String>;
        fn extract_symbols_from_str(path: &Path, source: &str) -> Vec<OutlineSymbol>;
        fn extract_symbols_with_lines(path: &Path, source: &str, lines: &[&str]) -> Vec<OutlineSymbol>;
        fn resolve_symbol_range(name: &str, symbols: &[OutlineSymbol], path: &Path, source: &str)
            -> Result<(usize, usize), String>;
        fn resolve_symbol_delete_range(name: &str, symbols: &[OutlineSymbol], path: &Path, source: &str)
            -> Result<(usize, usize), String>;
        fn resolve_symbol_edit_range(name: &str, symbols: &[OutlineSymbol], path: &Path, source: &str,
            kind: SymbolRangeKind) -> Result<(usize, usize), String>;
        fn js_module_call_exclusions(path: &Path, source: &str) -> Vec<(usize, usize)>;
        fn has_js_test_entrypoint(path: &Path, source: &str) -> bool;
        fn check_syntax(path: &Path, source: &str) -> SyntaxCheckReport;
        fn extract_noise_spans(path: &Path, source: &str) -> Vec<NoiseSpan>;
        fn literal_indent_ranges(path: &Path, source: &str) -> Option<Vec<std::ops::RangeInclusive<usize>>>;
        fn extract_imports(path: &Path, source: &str) -> Vec<ImportedModule>;
        fn analyze_bundle(path: &Path, source: &str, req: AstBundleRequest) -> AstBundle;
        fn analyze_cached_bundle(path: &Path, source: &str, req: AstBundleRequest, file_bytes: u64) -> AstBundle;
        fn analyze_bundle_with_calls(path: &Path, source: &str, req: AstBundleRequest,
            reserve: &dyn Fn() -> bool) -> (AstBundle, Option<CallGraphFile>);
        fn render_file_skeleton(path: &Path, source: &str, symbols: &[OutlineSymbol],
            exported_only: bool, mode: SkeletonMode) -> Option<String>;
    }
}

#[cfg(test)]
mod tests;
