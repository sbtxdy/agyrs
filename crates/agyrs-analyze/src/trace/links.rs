//! Reuse resolved calls only after the current walk, parse and import resolution.
//! A complete single-root scan has one ordered slot per definition. That lets us
//! reuse both directions, or link just the requested forward frontier.

use super::{Bindings, CallFunction, Edge, FileLang, Graph, TraceCache};
use crate::dep_graph::call_cache::{Version, function_bytes};
use crate::dep_graph::resolve::ImportResolver;
use crate::dep_graph::{ManifestFingerprints, are_manifest_fingerprints_stale};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

pub(super) const UNRESOLVED: &str = "unresolved or external calls";
const MAX_LINK_BYTES: usize = 12 * 1024 * 1024;
type Names = HashMap<(FileLang, String), Vec<usize>>;

#[derive(Default)]
pub(super) struct LinkCache {
    inner: Mutex<LinkCacheState>,
}

#[derive(Default)]
struct LinkCacheState {
    root: Option<Arc<Snapshot>>,
    scoped: Option<Arc<Snapshot>>,
    resolver: Option<CachedResolver>,
}

struct CachedResolver {
    root: PathBuf,
    resolver: Arc<ImportResolver>,
    manifests: ManifestFingerprints,
}

impl LinkCache {
    pub(super) fn fresh_resolver(
        &self,
        root: &Path,
    ) -> Option<(Arc<ImportResolver>, ManifestFingerprints)> {
        let (resolver, manifests) = {
            let state = self.inner.lock();
            let entry = state.resolver.as_ref()?;
            if entry.root != root {
                return None;
            }
            (Arc::clone(&entry.resolver), Arc::clone(&entry.manifests))
        };
        if resolver.extra_config_files_stale() || are_manifest_fingerprints_stale(&manifests) {
            None
        } else {
            Some((resolver, manifests))
        }
    }

    pub(super) fn store_resolver(
        &self,
        root: PathBuf,
        resolver: Arc<ImportResolver>,
        manifests: ManifestFingerprints,
    ) {
        self.inner.lock().resolver = Some(CachedResolver {
            root,
            resolver,
            manifests,
        });
    }

    #[cfg(test)]
    pub(super) fn root_syntax_arc(&self, relative: &str) -> Option<Arc<[CallFunction]>> {
        let state = self.inner.lock();
        let snap = state.root.as_ref()?;
        let SnapshotInputs::Incremental(files) = &snap.inputs else {
            return None;
        };
        files
            .iter()
            .find(|file| file.relative == relative)
            .map(|file| Arc::clone(&file.syntax))
    }

    #[cfg(test)]
    pub(super) fn cached_resolver_arc(&self) -> Option<Arc<ImportResolver>> {
        self.inner
            .lock()
            .resolver
            .as_ref()
            .map(|entry| Arc::clone(&entry.resolver))
    }
}

struct Snapshot {
    root: PathBuf,
    inputs: SnapshotInputs,
    callers: Vec<ResolvedCalls>,
    bytes: usize,
}

/// Large roots keep linked edges instead of a second copy of every call site.
/// Include even files without definitions: they can forward imports.
pub(super) struct ExactKey {
    pub resolver: Weak<ImportResolver>,
    pub files: Vec<(String, Version)>,
    pub exclude_tests: bool,
}

enum SnapshotInputs {
    Incremental(Vec<FileInputs>),
    Exact(ExactKey),
}

impl ExactKey {
    fn matches(&self, key: &ExactKey) -> bool {
        self.resolver.ptr_eq(&key.resolver)
            && self.exclude_tests == key.exclude_tests
            && self.files == key.files
    }
}

struct Reuse {
    mask: Vec<bool>,
    same_syntax: bool,
}

struct FileInputs {
    relative: String,
    bindings: Arc<Bindings>,
    syntax: Arc<[CallFunction]>,
}

struct ResolvedCalls {
    outgoing: Box<[Edge]>,
    incoming: Box<[Edge]>,
    issues: Box<[&'static str]>,
}

impl Snapshot {
    /// The candidate set includes ambiguous, shadowed and previously unresolved
    /// names. A declaration change can affect callers even without an old edge.
    fn reusable(&self, graph: &Graph, syntax: &[Arc<[CallFunction]>]) -> Option<Reuse> {
        let SnapshotInputs::Incremental(files) = &self.inputs else {
            return None;
        };
        if self.root != graph.sources.first()?.root || files.len() != syntax.len() {
            return None;
        }
        let mut reuse = Vec::with_capacity(self.callers.len());
        let mut same_syntax = true;
        for ((saved, source), current) in files.iter().zip(&graph.sources).zip(syntax) {
            let old = &saved.syntax;
            if saved.relative != source.relative || old.len() != current.len() {
                return None;
            }
            let same_bindings =
                Arc::ptr_eq(&saved.bindings, &source.bindings) || saved.bindings == source.bindings;
            if !same_bindings
                && source.family == FileLang::Rust
                && current.iter().any(|f| f.owner.is_some())
            {
                // Changing an impl's type import can change edges in other files.
                return None;
            }
            if Arc::ptr_eq(old, current) {
                reuse.extend(std::iter::repeat_n(same_bindings, current.len()));
                continue;
            }
            same_syntax = false;
            #[cfg(test)]
            DEEP_CHECKS.set(DEEP_CHECKS.get() + 1);
            for (before, after) in old.iter().zip(current.iter()) {
                // Source::evidence uses the declaration's owner and scopes, not
                // its display coordinates. Call sites include their own positions.
                if before.name != after.name
                    || before.owner != after.owner
                    || before.local_scope != after.local_scope
                    || before.module_scope != after.module_scope
                {
                    return None;
                }
                reuse.push(same_bindings && before.calls == after.calls);
            }
        }
        Some(Reuse {
            mask: reuse,
            same_syntax,
        })
    }

    fn capture(
        graph: &Graph,
        syntax: Vec<Arc<[CallFunction]>>,
        exact: Option<ExactKey>,
    ) -> Option<Self> {
        let root = &graph.sources.first()?.root;
        let mut bytes = size_of::<Self>()
            + root.as_os_str().len()
            + graph.functions.len() * size_of::<ResolvedCalls>();
        for function in &graph.functions {
            bytes += (function.outgoing.len() + function.incoming.len()) * size_of::<Edge>()
                + function.issues.len() * size_of::<&str>();
        }
        if bytes > MAX_LINK_BYTES {
            return None;
        }
        let inputs = if let Some(key) = exact {
            bytes += key.files.capacity() * size_of::<(String, Version)>()
                + key
                    .files
                    .iter()
                    .map(|(path, _)| path.capacity())
                    .sum::<usize>();
            if bytes > MAX_LINK_BYTES {
                return None;
            }
            SnapshotInputs::Exact(key)
        } else {
            // Charge the full parse even when shared with the syntax LRU: eviction
            // there must not leave an unbounded second owner here.
            bytes += graph.sources.len() * size_of::<FileInputs>();
            for (source, parsed) in graph.sources.iter().zip(&syntax) {
                bytes +=
                    source.relative.len() + source.bindings.link_weight() + function_bytes(parsed);
                if bytes > MAX_LINK_BYTES {
                    return None;
                }
            }
            let files = graph
                .sources
                .iter()
                .zip(syntax)
                .map(|(source, syntax)| FileInputs {
                    relative: source.relative.clone(),
                    bindings: Arc::clone(&source.bindings),
                    syntax,
                })
                .collect();
            SnapshotInputs::Incremental(files)
        };
        let callers = graph
            .functions
            .iter()
            .map(|function| ResolvedCalls {
                outgoing: function.outgoing.as_slice().into(),
                incoming: function.incoming.as_slice().into(),
                issues: function.issues.iter().copied().collect(),
            })
            .collect();
        Some(Self {
            root: root.clone(),
            inputs,
            callers,
            bytes,
        })
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static RELINKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static DEEP_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Graph {
    pub(super) fn restore_exact(&mut self, cache: &TraceCache, key: &ExactKey) -> bool {
        let links = cache.repo.dep_graph_extension(LinkCache::default);
        let Some(snapshot) = links.inner.lock().root.clone() else {
            return false;
        };
        let SnapshotInputs::Exact(saved) = &snapshot.inputs else {
            return false;
        };
        if !saved.matches(key) || snapshot.callers.len() != self.functions.len() {
            return false;
        }
        for (node, calls) in self.functions.iter_mut().zip(&snapshot.callers) {
            node.incoming.extend_from_slice(&calls.incoming);
            node.outgoing.extend_from_slice(&calls.outgoing);
            node.issues.extend(calls.issues.iter().copied());
            self.reverse_issues.extend(
                calls
                    .issues
                    .iter()
                    .copied()
                    .filter(|issue| *issue != UNRESOLVED),
            );
        }
        true
    }

    pub(super) fn index_names(
        &self,
        check: &impl Fn() -> Result<(), String>,
    ) -> Result<Names, String> {
        let mut names = Names::new();
        for (index, function) in self.functions.iter().enumerate() {
            if index.is_multiple_of(256) {
                check()?;
            }
            let source = &self.sources[function.file];
            let def = &function.definition;
            names
                .entry(source.lookup_key(&def.name))
                .or_default()
                .push(index);
            if def.name == "constructor"
                && let Some(class) = &def.owner
            {
                names
                    .entry(source.lookup_key(&format!("new {class}")))
                    .or_default()
                    .push(index);
            }
        }
        Ok(names)
    }

    pub(super) fn link(
        &mut self,
        cache: Option<&TraceCache>,
        exact: Option<ExactKey>,
        syntax: Vec<Arc<[CallFunction]>>,
        positions: Vec<usize>,
        check: impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let is_root = cache.is_some_and(|cache| cache.prefix.is_empty());
        let cache = cache.map(|cache| cache.repo.dep_graph_extension(LinkCache::default));
        let previous = cache.as_ref().and_then(|cache| {
            let state = cache.inner.lock();
            if is_root {
                state.root.clone()
            } else {
                state.scoped.clone()
            }
        });
        let reuse = previous
            .as_ref()
            .filter(|_| exact.is_none())
            .and_then(|saved| saved.reusable(self, &syntax));
        let all_reusable = reuse
            .as_ref()
            .is_some_and(|plan| plan.mask.iter().all(|&hit| hit));
        let mut names = None;
        let mut link_caller = |graph: &mut Graph, caller: usize| -> Result<(), String> {
            check()?;
            let function = &mut graph.functions[caller];
            let calls = &syntax[function.file][positions[caller]].calls;
            if calls.is_empty() {
                return Ok(());
            }
            if let (Some(saved), Some(plan)) = (&previous, &reuse)
                && plan.mask[caller]
            {
                let hit = &saved.callers[caller];
                function.outgoing.extend_from_slice(&hit.outgoing);
                function.issues.extend(hit.issues.iter().copied());
            } else {
                let index = match &names {
                    Some(index) => index,
                    None => names.insert(graph.index_names(&check)?),
                };
                graph.resolve_calls(caller, calls, index);
            }
            Ok(())
        };
        for caller in 0..self.functions.len() {
            link_caller(self, caller)?;
            let function = &self.functions[caller];
            self.reverse_issues.extend(
                function
                    .issues
                    .iter()
                    .copied()
                    .filter(|issue| *issue != UNRESOLVED),
            );
            if all_reusable && let Some(saved) = &previous {
                self.functions[caller]
                    .incoming
                    .extend_from_slice(&saved.callers[caller].incoming);
                continue;
            }
            for index in 0..function.outgoing.len() {
                let edge = self.functions[caller].outgoing[index];
                self.functions[edge.target].incoming.push(Edge {
                    target: caller,
                    ..edge
                });
            }
        }
        check()?;
        if let Some(cache) = cache
            && !reuse.is_some_and(|plan| plan.same_syntax && all_reusable)
        {
            let next = Snapshot::capture(self, syntax, exact).map(Arc::new);
            check()?;
            let mut state = cache.inner.lock();
            let slot = if is_root {
                &mut state.root
            } else {
                &mut state.scoped
            };
            // A concurrent scan may already have published a new snapshot.
            if slot.as_ref().map(Arc::as_ptr) == previous.as_ref().map(Arc::as_ptr) {
                *slot = next;
                let total = state.root.as_ref().map_or(0, |snap| snap.bytes)
                    + state.scoped.as_ref().map_or(0, |snap| snap.bytes);
                if total > MAX_LINK_BYTES {
                    // Never let a subdirectory scan evict the repository root snapshot.
                    state.scoped = None;
                }
            }
        }
        Ok(())
    }
}
