//! Hand off cold caller and dependency parses to this impact scan only.
use super::{MAX_BYTES, MAX_ENTRIES, MAX_FILE_BYTES, MAX_FILES, family, links};
use agyrs_core::lang::FileLang;
use agyrs_core::workspace::WorkspaceEngine;
use agyrs_core::{
    AstAnalyzer, AstBundle, AstBundleRequest, CallGraphFile, ImportedModule, OutlineSymbol,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

struct Syntax {
    source: Box<str>,
    graph: CallGraphFile,
    imports: Vec<ImportedModule>,
}

#[derive(Default)]
struct Pending {
    files: HashMap<PathBuf, Syntax>,
    reserved: usize,
    bytes: usize,
    entries: usize,
}

pub(crate) struct ImpactAnalyzer<'a> {
    inner: &'a dyn AstAnalyzer,
    language: FileLang,
    engine: &'a WorkspaceEngine,
    root: &'a Path,
    deadline: Instant,
    request: &'a tokio::sync::oneshot::Sender<()>,
    pending: OnceLock<Option<Mutex<Pending>>>,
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
    fn cold(&self) -> Option<Mutex<Pending>> {
        let repo = self.engine.get_tracked_repo(self.root)?;
        if repo.root() != self.root
            || repo
                .dep_graph_extension(links::LinkCache::default)
                .has_root()
            || repo.has_trace_cache()
        {
            return None;
        }
        Some(Mutex::default())
    }
}

impl AstAnalyzer for ImpactAnalyzer<'_> {
    fn analyze_bundle(&self, path: &Path, source: &str, req: AstBundleRequest) -> AstBundle {
        if !req.imports
            || source.len() > MAX_FILE_BYTES as usize
            || family(path) != Some(self.language)
            || self.request.is_closed()
            || Instant::now() >= self.deadline
        {
            return self.inner.analyze_bundle(path, source, req);
        }
        let Some(pending) = self.pending.get_or_init(|| self.cold()) else {
            return self.inner.analyze_bundle(path, source, req);
        };
        // Reserve only when a tree exists, just before the optional traversal.
        // The trace scan still admits files independently in its own order.
        let reserve = || {
            let mut state = pending.lock();
            if self.request.is_closed()
                || Instant::now() >= self.deadline
                || state.reserved >= MAX_FILES
                || state.bytes + source.len() > MAX_BYTES
                || state.entries >= MAX_ENTRIES
                || state.files.contains_key(path)
            {
                return false;
            }
            state.reserved += 1;
            state.bytes += source.len();
            true
        };
        let (bundle, graph) = self
            .inner
            .analyze_bundle_with_calls(path, source, req, &reserve);
        if let Some(graph) = graph
            && !self.request.is_closed()
            && Instant::now() < self.deadline
        {
            let entries = graph.module_calls.len()
                + graph
                    .functions
                    .iter()
                    .map(|f| 1 + f.calls.len())
                    .sum::<usize>();
            let syntax = Syntax {
                source: source.into(),
                graph,
                imports: bundle.imports.clone(),
            };
            let mut state = pending.lock();
            state.entries += entries;
            if state.entries <= MAX_ENTRIES {
                state.files.insert(path.to_owned(), syntax);
            }
        }
        bundle
    }

    fn extract_calls_and_imports(
        &self,
        path: &Path,
        source: &str,
    ) -> Option<(CallGraphFile, Vec<ImportedModule>)> {
        // Trace has checked the live file and both of its own caches. The bundle
        // may have used normalized line endings or an earlier file version.
        let syntax = self
            .pending
            .get()
            .and_then(Option::as_ref)
            .and_then(|pending| pending.lock().files.remove(path));
        if let Some(syntax) = syntax
            && syntax.source.as_ref() == source
        {
            return Some((syntax.graph, syntax.imports));
        }
        self.inner.extract_calls_and_imports(path, source)
    }

    fn call_graph_abi(&self) -> Option<&'static str> {
        self.inner.call_graph_abi()
    }

    fn is_supported_path(&self, path: &Path) -> bool {
        self.inner.is_supported_path(path)
    }

    fn extract_symbols(&self, path: &Path, lines: &[&str]) -> Vec<OutlineSymbol> {
        self.inner.extract_symbols(path, lines)
    }

    fn extract_imports(&self, path: &Path, source: &str) -> Vec<ImportedModule> {
        self.inner.extract_imports(path, source)
    }

    fn extract_call_graph(&self, path: &Path, source: &str) -> Option<CallGraphFile> {
        self.inner.extract_call_graph(path, source)
    }

    fn js_module_call_exclusions(&self, path: &Path, source: &str) -> Vec<(usize, usize)> {
        self.inner.js_module_call_exclusions(path, source)
    }

    fn has_js_test_entrypoint(&self, path: &Path, source: &str) -> bool {
        self.inner.has_js_test_entrypoint(path, source)
    }
}
