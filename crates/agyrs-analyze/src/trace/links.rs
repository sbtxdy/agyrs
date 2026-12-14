//! Reuse resolved calls only after the current walk, parse and import resolution.
//! A complete single-root scan has one ordered slot per definition. That lets us
//! replay target indices directly while rebuilding incoming edges in caller order.

use super::{Bindings, CallFunction, Edge, Graph, TraceCache};
use crate::dep_graph::call_cache::function_bytes;
use crate::dep_graph::resolve::ImportResolver;
use crate::dep_graph::{ManifestFingerprints, are_manifest_fingerprints_stale};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) const UNRESOLVED: &str = "unresolved or external calls";
const MAX_LINK_BYTES: usize = 12 * 1024 * 1024;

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
        snap.files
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
    files: Vec<FileInputs>,
    callers: Vec<ResolvedCalls>,
    bytes: usize,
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
    issues: Box<[&'static str]>,
}

impl Snapshot {
    /// The candidate set includes ambiguous, shadowed and previously unresolved
    /// names. A declaration change can affect callers even without an old edge.
    fn reusable(&self, graph: &Graph, syntax: &[Arc<[CallFunction]>]) -> Option<Reuse> {
        if self.root != graph.sources.first()?.root || self.files.len() != syntax.len() {
            return None;
        }
        let mut reuse = Vec::with_capacity(self.callers.len());
        let mut same_syntax = true;
        for ((saved, source), current) in self.files.iter().zip(&graph.sources).zip(syntax) {
            let old = &saved.syntax;
            if saved.relative != source.relative || old.len() != current.len() {
                return None;
            }
            let same_bindings = saved.bindings == source.bindings;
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

    fn capture(graph: &Graph, syntax: Vec<Arc<[CallFunction]>>) -> Option<Self> {
        let root = &graph.sources.first()?.root;
        // Charge the full parse even when shared with the syntax LRU: eviction
        // there must not leave an unbounded second owner here.
        let mut bytes = root.as_os_str().len()
            + graph.sources.len() * size_of::<FileInputs>()
            + graph.functions.len() * size_of::<ResolvedCalls>();
        for (source, parsed) in graph.sources.iter().zip(&syntax) {
            bytes += source.relative.len() + source.bindings.link_weight() + function_bytes(parsed);
            if bytes > MAX_LINK_BYTES {
                return None;
            }
        }
        for function in &graph.functions {
            bytes += function.outgoing.len() * size_of::<Edge>()
                + function.issues.len() * size_of::<&str>();
        }
        if bytes > MAX_LINK_BYTES {
            return None;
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
        let callers = graph
            .functions
            .iter()
            .map(|function| ResolvedCalls {
                outgoing: function.outgoing.as_slice().into(),
                issues: function.issues.iter().copied().collect(),
            })
            .collect();
        Some(Self {
            root: root.clone(),
            files,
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
    pub(super) fn link(
        &mut self,
        cache: Option<&TraceCache>,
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
            .and_then(|saved| saved.reusable(self, &syntax));
        let mut names: HashMap<_, Vec<usize>> = HashMap::new();
        for (caller, position) in positions.into_iter().enumerate() {
            check()?;
            let function = &mut self.functions[caller];
            let calls = &syntax[function.file][position].calls;
            if calls.is_empty() {
                continue;
            }
            if let (Some(saved), Some(plan)) = (&previous, &reuse)
                && plan.mask[caller]
            {
                let hit = &saved.callers[caller];
                function.outgoing.extend_from_slice(&hit.outgoing);
                function.issues.extend(hit.issues.iter().copied());
            } else {
                #[cfg(test)]
                RELINKED.set(RELINKED.get() + 1);
                if names.is_empty() {
                    for (index, function) in self.functions.iter().enumerate() {
                        if index.is_multiple_of(256) {
                            check()?;
                        }
                        let key = self.sources[function.file].lookup_key(&function.definition.name);
                        names.entry(key).or_default().push(index);
                    }
                }
                self.resolve_calls(caller, calls, &names);
            }
            let function = &self.functions[caller];
            self.reverse_issues.extend(
                function
                    .issues
                    .iter()
                    .copied()
                    .filter(|issue| *issue != UNRESOLVED),
            );
            for index in 0..function.outgoing.len() {
                let edge = self.functions[caller].outgoing[index];
                self.functions[edge.target].incoming.push(Edge {
                    target: caller,
                    line: edge.line,
                });
            }
        }
        check()?;
        if let Some(cache) = cache
            && !reuse.is_some_and(|plan| plan.same_syntax && plan.mask.iter().all(|&hit| hit))
        {
            let next = Snapshot::capture(self, syntax).map(Arc::new);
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
