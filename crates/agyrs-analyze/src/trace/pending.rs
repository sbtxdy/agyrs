//! Hand off cold caller and dependency parses to this impact scan only.
use super::{MAX_BYTES, MAX_ENTRIES, MAX_FILE_BYTES, MAX_FILES, family, links};
use crate::dep_graph::call_cache::{function_bytes, import_bytes};
use agyrs_core::lang::FileLang;
use agyrs_core::paths::{strip_windows_verbatim, to_windows_io_path};
use agyrs_core::rev::sha256_hex;
use agyrs_core::structural::StructuralPattern;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{
    AstAnalyzer, AstBundle, AstBundleRequest, CallFunction, CallGraphFile, ImportedModule,
    JsCallSite, JsModuleNames, JsPreview, NoiseSpan, OutlineSymbol, SkeletonMode, SymbolRangeKind,
    SyntaxCheckReport,
};
use parking_lot::Mutex;
use std::collections::{HashMap, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

struct Syntax {
    digest: String,
    source_bytes: usize,
    functions: Vec<CallFunction>,
    partial: bool,
    imports: Vec<ImportedModule>,
}

// Cumulative per request, independent of trace's own admission order. Keep a
// slot even for in-flight, discarded or consumed results. No refunds on take.
#[derive(Default)]
struct Pending {
    files: HashMap<PathBuf, Option<Box<Syntax>>>,
    source_bytes: usize,
    entries: usize,
    syntax_bytes: usize,
}

impl Pending {
    fn reserve(&mut self, path: PathBuf, bytes: usize) -> bool {
        if self.files.len() >= MAX_FILES
            || bytes > MAX_BYTES - self.source_bytes
            || self.entries >= MAX_ENTRIES
        {
            return false;
        }
        let Entry::Vacant(slot) = self.files.entry(path) else {
            return false;
        };
        slot.insert(None);
        self.source_bytes += bytes;
        true
    }

    // The tree must be walked before its size is known. Charge completed
    // traversals under the same lock before copying any imports.
    fn charge(&mut self, count: usize, bytes: usize) -> bool {
        if count > MAX_ENTRIES - self.entries {
            self.entries = MAX_ENTRIES;
            return false;
        }
        self.entries += count;
        // Grouped imports can expand a short source into very long paths.
        // Bound the retained syntax separately from the input byte budget.
        if bytes > MAX_BYTES - self.syntax_bytes {
            return false;
        }
        self.syntax_bytes += bytes;
        true
    }
}

pub(crate) struct ImpactAnalyzer<'a> {
    inner: &'a dyn AstAnalyzer,
    language: FileLang,
    engine: &'a WorkspaceEngine,
    root: &'a Path,
    deadline: Instant,
    request: &'a tokio::sync::oneshot::Sender<()>,
    pending: OnceLock<Option<PendingCalls>>,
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
        Some(Self {
            inner,
            language: family(target)?,
            engine: engine?,
            root,
            deadline,
            request,
            pending: OnceLock::new(),
        })
    }

    // Text ranking only borrows an existing repo. Wait until a real bundle
    // miss, after the caller scan has registered the root, to probe once.
    fn cold(&self) -> Option<PendingCalls> {
        let repo = self.engine.get_tracked_repo(self.root)?;
        if repo.root() != self.root
            || repo
                .dep_graph_extension(links::LinkCache::default)
                .has_root()
            || repo.has_trace_cache()
        {
            return None;
        }
        Some(PendingCalls::default())
    }

    fn active(&self) -> bool {
        !self.request.is_closed() && Instant::now() < self.deadline
    }

    pub(crate) fn pending(&self) -> Option<&PendingCalls> {
        self.pending.get()?.as_ref()
    }
}

#[derive(Default)]
pub(crate) struct PendingCalls {
    state: Mutex<Pending>,
}

impl PendingCalls {
    pub(super) fn release_unused(&self) {
        // Release speculative results outside the lock before linking and saving.
        let unused = std::mem::take(&mut self.state.lock().files);
        drop(unused);
    }

    // Trace supplies its full digest after checking the live file and caches.
    // A bundle may have seen normalized line endings or an older version.
    pub(super) fn take(
        &self,
        path: &Path,
        source_bytes: usize,
        digest: &str,
    ) -> Option<(Vec<CallFunction>, bool, Vec<ImportedModule>)> {
        let syntax = self.state.lock().files.get_mut(path)?.take()?;
        if syntax.source_bytes != source_bytes || syntax.digest != digest {
            return None;
        }
        Some((syntax.functions, syntax.partial, syntax.imports))
    }
}

// Only analyze_cached_bundle is intercepted. Forward even methods with defaults:
// providers can override them independently (including the two cache ABIs).
macro_rules! forward {
    ($(fn $name:ident $(<$lt:lifetime>)? ($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $name $(<$lt>)? (&self, $($arg: $ty),*) -> $ret {
            self.inner.$name($($arg),*)
        })*
    };
}

impl AstAnalyzer for ImpactAnalyzer<'_> {
    fn analyze_cached_bundle(
        &self,
        path: &Path,
        source: &str,
        req: AstBundleRequest,
        file_bytes: u64,
    ) -> AstBundle {
        // A CRLF-normalized bundle cannot be reused for trace's original text.
        // A length match never authorizes reuse: take() checks the live digest.
        if !req.imports
            || file_bytes != source.len() as u64
            || file_bytes > MAX_FILE_BYTES
            || family(path) != Some(self.language)
            || !self.active()
            || !(path.starts_with(self.root)
                || strip_windows_verbatim(path.to_owned()).starts_with(self.root))
        {
            return self
                .inner
                .analyze_cached_bundle(path, source, req, file_bytes);
        }
        let Some(pending) = self.pending.get_or_init(|| self.cold()) else {
            return self
                .inner
                .analyze_cached_bundle(path, source, req, file_bytes);
        };
        // Use the same long-path representation as trace's input catalog.
        let key = to_windows_io_path(path);
        let reserve = || {
            let key = key.as_ref().to_owned();
            let mut state = pending.state.lock();
            self.active() && state.reserve(key, source.len())
        };
        let (bundle, graph) = self
            .inner
            .analyze_bundle_with_calls(path, source, req, &reserve);
        let Some(graph) = graph else {
            return bundle;
        };
        let entries = graph.module_calls.len()
            + bundle.imports.len()
            + graph
                .functions
                .iter()
                .map(|f| 1 + f.calls.len())
                .sum::<usize>();
        let bytes = function_bytes(&graph.functions)
            + (graph.functions.capacity() - graph.functions.len()) * size_of::<CallFunction>()
            + import_bytes(&bundle.imports);
        if !self.active() || !pending.state.lock().charge(entries, bytes) {
            return bundle;
        }
        // Only named callers enter trace. Keep their original allocations.
        drop(graph.module_calls);
        let syntax = Box::new(Syntax {
            digest: sha256_hex(source.as_bytes()),
            source_bytes: source.len(),
            functions: graph.functions,
            partial: graph.partial,
            imports: bundle.imports.clone(),
        });
        if self.active()
            && let Some(slot @ None) = pending.state.lock().files.get_mut(key.as_ref())
        {
            *slot = Some(syntax);
        }
        bundle
    }

    forward! {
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
        fn extract_imports(path: &Path, source: &str) -> Vec<ImportedModule>;
        fn analyze_bundle(path: &Path, source: &str, req: AstBundleRequest) -> AstBundle;
        fn analyze_bundle_with_calls(path: &Path, source: &str, req: AstBundleRequest,
            reserve: &dyn Fn() -> bool) -> (AstBundle, Option<CallGraphFile>);
        fn render_file_skeleton(path: &Path, source: &str, symbols: &[OutlineSymbol],
            exported_only: bool, mode: SkeletonMode) -> Option<String>;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDirGuard;
    use agyrs_outline::TreeSitterAstAnalyzer;
    use std::time::Duration;

    #[test]
    fn impact_hands_off_only_identical_bundle_inputs_once() {
        let ws = TempDirGuard::new("impact-bundle");
        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(ws.path());
        let root = repo.root();
        let trace_path = |rel: &str| to_windows_io_path(&root.join(rel)).into_owned();
        let path = trace_path("src/lib.rs");
        let provider = TreeSitterAstAnalyzer;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let shared = ImpactAnalyzer::for_target(
            &provider,
            Some(&engine),
            root,
            &path,
            Instant::now() + Duration::from_secs(5),
            &tx,
        )
        .unwrap();
        let source = "use crate::api::run;\nfn main() { run(); }\n";
        let req = AstBundleRequest {
            symbols: true,
            noise_spans: true,
            imports: true,
        };
        assert_eq!(shared.snapshot_abi(), provider.snapshot_abi());
        assert_eq!(shared.call_graph_abi(), provider.call_graph_abi());
        assert!(shared.check_syntax(&path, source).supported);
        let analyze =
            |file: &Path| shared.analyze_cached_bundle(file, source, req, source.len() as u64);
        let outside = root.with_file_name("other.rs");
        analyze(&outside);
        assert!(shared.pending().is_none());
        let crlf = source.replace('\n', "\r\n");
        let normalized = engine.ast_cache().get_or_compute_bundle_canonical(
            &trace_path("normalized.rs"),
            agyrs_core::workspace::FileFingerprint {
                len: crlf.len() as u64,
                mtime_ns: 1,
            },
            source,
            &shared,
            req,
        );
        assert!(shared.pending().is_none());
        let bundle = analyze(&path);
        let pending = shared.pending().unwrap();
        let (expected, imports) = provider.extract_calls_and_imports(&path, source).unwrap();
        let digest = sha256_hex(source.as_bytes());
        let len = source.len();
        assert!(pending.take(&outside, len, &digest).is_none());
        let (functions, partial, saved) = pending.take(&path, len, &digest).unwrap();
        assert_eq!(functions[0].calls, expected.functions[0].calls);
        assert_eq!(partial, expected.partial);
        assert_eq!(bundle.imports, imports);
        assert_eq!(normalized.imports.as_deref(), Some(imports.as_slice()));
        assert_eq!(saved, imports);
        assert!(pending.take(&path, len, &digest).is_none());

        // Isolate both checks, including a matching 12-character revision.
        let mut wrong = sha256_hex(b"other");
        wrong.replace_range(..12, &digest[..12]);
        for (name, bytes, hash) in [
            ("length.rs", len + 1, digest.clone()),
            ("hash.rs", len, wrong),
            ("lines.rs", crlf.len(), sha256_hex(crlf.as_bytes())),
        ] {
            let file = trace_path(name);
            analyze(&file);
            assert!(pending.take(&file, bytes, &hash).is_none());
        }
        let file = trace_path("changed.rs");
        analyze(&file);
        let changed = source.replace("run", "new");
        let (_, parsed) =
            super::super::parse_file(&provider, None, &file, "", &changed, None, Some(pending))
                .unwrap();
        assert_eq!(parsed.functions[0].calls[0].name, "new");
        assert!(pending.take(&file, len, &digest).is_none());
        let bom = format!("\u{feff}{source}");
        let (_, graph) = shared.analyze_bundle_with_calls(&path, &bom, req, &|| true);
        assert!(graph.is_none());
        let deep = root.join("long".repeat(60)).join("lib.rs");
        let plain = strip_windows_verbatim(deep.clone());
        let io = to_windows_io_path(&plain);
        assert_ne!(io.as_ref(), plain);
        analyze(&deep);
        assert!(pending.take(&io, len, &digest).is_some());
        let prefixed = io.with_file_name("other.rs");
        analyze(&prefixed);
        assert!(pending.take(&prefixed, len, &digest).is_some());
        analyze(&trace_path("unused.rs"));
        assert!(pending.state.lock().files.values().any(Option::is_some));
        pending.release_unused();
        assert!(pending.state.lock().files.is_empty());
        drop(rx);
        let file = trace_path("cancelled.rs");
        assert_eq!(analyze(&file).imports, imports);
        assert!(pending.take(&file, len, &digest).is_none());
    }

    #[test]
    fn reservations_are_cumulative_and_exclude_in_flight_duplicates() {
        let mut pending = Pending::default();
        assert!(pending.reserve("a.rs".into(), 1));
        assert!(!pending.reserve("a.rs".into(), 1));
        assert!(pending.reserve("b.rs".into(), MAX_BYTES - 1));
        assert!(!pending.reserve("c.rs".into(), 1));
        assert!(pending.charge(MAX_ENTRIES - 1, 1));
        assert!(!pending.charge(2, 0));
        assert!(!pending.reserve("d.rs".into(), 0));
        let mut expanded = Pending::default();
        assert!(!expanded.charge(1, MAX_BYTES + 1));
        assert!(expanded.charge(1, MAX_BYTES));
        assert!(!expanded.charge(1, 1));
    }
}
