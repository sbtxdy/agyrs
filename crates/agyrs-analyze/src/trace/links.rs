//! Reuse resolved calls only after the current walk, parse and import resolution.
//! A complete single-root scan has one ordered slot per definition. That lets us
//! reuse both directions, or link just the requested forward frontier.

mod changes;

use super::{Bindings, CallFunction, Edge, FileLang, Graph, Source, TraceCache};
use crate::dep_graph::call_cache::{Version, declaration, function_bytes};
use crate::dep_graph::resolve::ImportResolver;
use crate::dep_graph::{ManifestFingerprints, are_manifest_fingerprints_stale};
use changes::{Changes, Lookups, Slots};
use parking_lot::Mutex;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

pub(super) const UNRESOLVED: &str = "unresolved or external calls";
const MAX_LINK_BYTES: usize = 12 * 1024 * 1024;
// Choose the language once per caller so ordinary call sites can borrow
// their lookup strings instead of constructing owned composite keys.
pub(super) type Names = HashMap<FileLang, HashMap<String, Vec<usize>>>;

#[derive(Default)]
pub(super) struct LinkCache {
    inner: Mutex<LinkCacheState>,
}

#[derive(Default)]
struct LinkCacheState {
    root: Option<Arc<Snapshot>>,
    scoped: Option<Arc<Snapshot>>,
    resolver: Option<Arc<CachedResolver>>,
}

pub(super) struct CachedResolver {
    root: PathBuf,
    resolver: Arc<ImportResolver>,
    manifests: ManifestFingerprints,
}

impl CachedResolver {
    pub(super) fn fresh(&self, root: &Path) -> Option<(Arc<ImportResolver>, ManifestFingerprints)> {
        (self.root == root
            && !self.resolver.extra_config_files_stale()
            && !are_manifest_fingerprints_stale(&self.manifests))
        .then(|| (Arc::clone(&self.resolver), Arc::clone(&self.manifests)))
    }
}

impl LinkCache {
    pub(super) fn has_root(&self) -> bool {
        self.inner.lock().root.is_some()
    }

    pub(super) fn resolver(&self) -> Option<Arc<CachedResolver>> {
        self.inner.lock().resolver.clone()
    }

    pub(super) fn publish_resolver(
        &self,
        previous: Option<&Arc<CachedResolver>>,
        root: &Path,
        resolver: Arc<ImportResolver>,
        manifests: ManifestFingerprints,
    ) -> Arc<ImportResolver> {
        let mut state = self.inner.lock();
        if let Some(current) = &state.resolver
            && previous.is_none_or(|old| !Arc::ptr_eq(old, current))
        {
            // Concurrent cold scans must agree on the Arc used to key calls
            // and links. Check the winning walk and configuration outside the lock.
            let current = Arc::clone(current);
            drop(state);
            if current.resolver.known_files() == resolver.known_files()
                && let Some((shared, _)) = current.fresh(root)
            {
                return shared;
            }
            return resolver;
        }
        state.resolver = Some(Arc::new(CachedResolver {
            root: root.to_owned(),
            resolver: Arc::clone(&resolver),
            manifests,
        }));
        resolver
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
        self.resolver().map(|entry| Arc::clone(&entry.resolver))
    }
}

struct Snapshot {
    root: PathBuf,
    inputs: SnapshotInputs,
    lookups: Option<Lookups>,
    callers: Box<[CallEnds]>,
    edges: Box<[Edge]>,
    issues: Box<[&'static str]>,
    bytes: usize,
}

/// Large roots keep linked edges instead of a second copy of every call site.
/// Include even files without definitions: they can forward imports.
pub(super) struct ExactKey {
    pub resolver: Weak<ImportResolver>,
    // Compact entries can outlive their bound files. Retain the full raw
    // digest so equal metadata cannot resurrect another revision's edges.
    pub files: Vec<(String, Version, String)>,
    pub exclude_tests: bool,
}

enum SnapshotInputs {
    Incremental(Vec<FileInputs>),
    Exact(ExactKey, Option<Vec<FileInputs>>),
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
    slots: Option<Slots>,
}

struct FileInputs {
    relative: String,
    bindings: Arc<Bindings>,
    syntax: Arc<[CallFunction]>,
}

// Each slot appends its outgoing then incoming edges in traversal order.
// The previous slot's ends are this slot's starts, including for empty lists.
#[derive(Clone, Copy, Default)]
struct CallEnds {
    outgoing: usize,
    incoming: usize,
    issues: usize,
}

struct ResolvedCalls<'a> {
    outgoing: &'a [Edge],
    incoming: &'a [Edge],
    issues: &'a [&'static str],
}

impl Snapshot {
    fn calls(&self, caller: usize) -> ResolvedCalls<'_> {
        let start = caller
            .checked_sub(1)
            .map(|prev| self.callers[prev])
            .unwrap_or_default();
        let end = self.callers[caller];
        ResolvedCalls {
            outgoing: &self.edges[start.incoming..end.outgoing],
            incoming: &self.edges[end.outgoing..end.incoming],
            issues: &self.issues[start.issues..end.issues],
        }
    }

    /// The candidate set includes ambiguous, shadowed and previously unresolved
    /// names. A declaration change can affect callers even without an old edge.
    fn reusable(
        &self,
        graph: &Graph,
        syntax: &[Arc<[CallFunction]>],
        exact: Option<&ExactKey>,
    ) -> Option<Reuse> {
        let (files, versions) = match (&self.inputs, exact) {
            // A compact walk can lose its exact key if a file lacks a live
            // stamp. Deferred empty call lists cannot be compared as syntax.
            (SnapshotInputs::Incremental(files), None)
                if !graph.sources.iter().any(|source| source.deferred) =>
            {
                (files, None)
            }
            (SnapshotInputs::Exact(old, Some(files)), Some(new))
                if !new.exclude_tests && old.resolver.ptr_eq(&new.resolver) =>
            {
                (files, Some((old, new)))
            }
            _ => return None,
        };
        if self.root != graph.sources.first()?.root || files.len() != syntax.len() {
            return None;
        }
        let mut reuse = Vec::with_capacity(graph.functions.len());
        let mut changes = Changes::default();
        let mut same_syntax = versions.is_none();
        for ((saved, source), current) in files.iter().zip(&graph.sources).zip(syntax) {
            let old = &saved.syntax;
            if saved.relative != source.relative() {
                return None;
            }
            let same_bindings =
                Arc::ptr_eq(&saved.bindings, &source.bindings) || saved.bindings == source.bindings;
            if !same_bindings
                && source.family == FileLang::Rust
                && old.iter().chain(current.iter()).any(|f| f.owner.is_some())
            {
                // Changing an impl's type import can change edges in other files.
                return None;
            }
            // Compact snapshots retain declarations only. A version hit proves
            // the calls are unchanged, but a reexport can still change bindings.
            let same_calls = if let Some((before, after)) = versions {
                before.files.get(source.id.input) == Some(after.files.get(source.id.input)?)
            } else {
                Arc::ptr_eq(old, current)
            };
            if same_calls && old.len() == current.len() {
                reuse.extend(std::iter::repeat_n(same_bindings, current.len()));
                continue;
            }
            same_syntax = false;
            #[cfg(test)]
            DEEP_CHECKS.set(DEEP_CHECKS.get() + 1);
            if versions.is_some() && source.family == FileLang::Rust {
                changes.compare(old, current);
                reuse.extend(std::iter::repeat_n(false, current.len()));
                continue;
            }
            if old.len() != current.len() {
                return None;
            }
            for (before, after) in old.iter().zip(current.iter()) {
                // Source::evidence uses the declaration's owner and scopes, not
                // its display coordinates. Call sites include their own positions.
                if !changes::same_declaration(before, after) {
                    return None;
                }
                reuse.push(versions.is_none() && same_bindings && before.calls == after.calls);
            }
        }
        changes.invalidate(self.lookups.as_ref(), syntax, &mut reuse)?;
        let slots = if changes.shifted {
            Some(Slots::build(self, files, syntax, &reuse)?)
        } else {
            None
        };
        Some(Reuse {
            mask: reuse,
            same_syntax,
            slots,
        })
    }

    // Charge retained data even when shared with the syntax LRU: eviction
    // there must not leave an unbounded second owner here.
    fn retain_files(
        graph: &Graph,
        syntax: &[Arc<[CallFunction]>],
        compact: bool,
        bytes: &mut usize,
    ) -> Option<Vec<FileInputs>> {
        let mut weight = *bytes + graph.sources.len() * size_of::<FileInputs>();
        let mut files = Vec::with_capacity(graph.sources.len());
        for (source, parsed) in graph.sources.iter().zip(syntax) {
            let syntax = if compact && !source.deferred {
                parsed.iter().map(declaration).collect()
            } else {
                Arc::clone(parsed)
            };
            weight +=
                source.relative().len() + source.bindings.link_weight() + function_bytes(&syntax);
            if weight > MAX_LINK_BYTES {
                return None;
            }
            files.push(FileInputs {
                relative: source.relative().to_owned(),
                bindings: Arc::clone(&source.bindings),
                syntax,
            });
        }
        *bytes = weight;
        Some(files)
    }

    fn capture(
        graph: &Graph,
        syntax: Vec<Arc<[CallFunction]>>,
        exact: Option<ExactKey>,
        previous: Option<&Self>,
        check: &impl Fn() -> Result<(), String>,
    ) -> Result<Option<Self>, String> {
        let Some(first) = graph.sources.first() else {
            return Ok(None);
        };
        let root = &first.root;
        let mut edge_count = 0;
        let mut issue_count = 0;
        for function in &graph.functions {
            edge_count += function.outgoing.len() + function.incoming.len();
            issue_count += function.issues.len();
        }
        let mut bytes = size_of::<Self>()
            + root.as_os_str().len()
            + graph.functions.len() * size_of::<CallEnds>()
            + edge_count * size_of::<Edge>()
            + issue_count * size_of::<&str>();
        if bytes > MAX_LINK_BYTES {
            return Ok(None);
        }
        let mut lookups = None;
        let inputs = if let Some(key) = exact {
            bytes += key.files.capacity() * size_of::<(String, Version, String)>()
                + key
                    .files
                    .iter()
                    .map(|(path, _, digest)| path.capacity() + digest.capacity())
                    .sum::<usize>();
            if bytes > MAX_LINK_BYTES {
                return Ok(None);
            }
            // Keep exact replay available even when declarations would exceed
            // the cache budget. Filtered slots do not align with full syntax.
            let retained = if key.exclude_tests {
                None
            } else {
                Self::retain_files(graph, &syntax, true, &mut bytes)
            };
            if retained.is_some() {
                lookups = Lookups::capture(graph, &syntax, previous, &mut bytes, check)?;
            }
            SnapshotInputs::Exact(key, retained)
        } else {
            let Some(files) = Self::retain_files(graph, &syntax, false, &mut bytes) else {
                return Ok(None);
            };
            SnapshotInputs::Incremental(files)
        };
        drop(syntax);
        let mut edges = Vec::with_capacity(edge_count);
        let mut issues = Vec::with_capacity(issue_count);
        let callers = graph
            .functions
            .iter()
            .map(|function| {
                edges.extend_from_slice(&function.outgoing);
                let outgoing = edges.len();
                edges.extend_from_slice(&function.incoming);
                issues.extend(function.issues.iter().copied());
                CallEnds {
                    outgoing,
                    incoming: edges.len(),
                    issues: issues.len(),
                }
            })
            .collect();
        Ok(Some(Self {
            root: root.clone(),
            inputs,
            lookups,
            callers,
            edges: edges.into_boxed_slice(),
            issues: issues.into_boxed_slice(),
            bytes,
        }))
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
        let SnapshotInputs::Exact(saved, _) = &snapshot.inputs else {
            return false;
        };
        if !saved.matches(key) || snapshot.callers.len() != self.functions.len() {
            return false;
        }
        for (index, node) in self.functions.iter_mut().enumerate() {
            let calls = snapshot.calls(index);
            node.incoming = calls.incoming.to_vec();
            node.outgoing = calls.outgoing.to_vec();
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
            let names = names.entry(source.family).or_default();
            names
                .entry(source.lookup_name(&def.name).into_owned())
                .or_default()
                .push(index);
            if def.name == "constructor"
                && let Some(class) = &def.owner
            {
                names
                    .entry(source.lookup_name(&format!("new {class}")).into_owned())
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
        mut syntax: Vec<Arc<[CallFunction]>>,
        positions: Vec<usize>,
        load_calls: impl Fn(&mut Source, &mut Arc<[CallFunction]>) -> Result<(), String> + Sync,
        check: impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let is_root = cache.is_some_and(|cache| cache.prefix.is_empty());
        let disk = cache.and_then(|cache| cache.disk.as_ref().map(|disk| (disk, &cache.repo)));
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
            .and_then(|saved| saved.reusable(self, &syntax, exact.as_ref()));
        // Resolve against the same snapshot used to decide which deferred
        // files need parsing, even if another request publishes in between.
        if self.sources.iter().any(|source| source.deferred) {
            let mut needed = vec![false; self.sources.len()];
            for (index, function) in self.functions.iter().enumerate() {
                if function.has_calls && !reuse.as_ref().is_some_and(|plan| plan.mask[index]) {
                    needed[function.file] = true;
                }
            }
            let mut pending: Vec<_> = self
                .sources
                .iter_mut()
                .zip(&mut syntax)
                .zip(needed)
                .filter_map(|((source, calls), needed)| {
                    (source.deferred && needed).then_some((source, calls))
                })
                .collect();
            for batch in pending.chunks_mut(48) {
                check()?;
                batch
                    .par_iter_mut()
                    .try_for_each(|(source, calls)| load_calls(source, calls))?;
            }
        }
        // Scan::push omits files without declarations. A resized source
        // therefore always contributes at least one invalidated caller slot.
        let all_reusable = reuse
            .as_ref()
            .is_some_and(|plan| plan.mask.iter().all(|&hit| hit));
        let restored = disk.is_some_and(|(session, _)| session.restore(self));
        let mut names = None;
        let mut link_caller = |graph: &mut Graph, caller: usize| -> Result<(), String> {
            check()?;
            let function = &mut graph.functions[caller];
            if restored || !function.has_calls {
                return Ok(());
            }
            if let (Some(saved), Some(plan)) = (&previous, &reuse)
                && plan.mask[caller]
            {
                let caller = plan
                    .slots
                    .as_ref()
                    .map_or(caller, |slots| slots.callers[caller]);
                let hit = saved.calls(caller);
                function.outgoing = hit.outgoing.to_vec();
                if let Some(slots) = &plan.slots {
                    for edge in &mut function.outgoing {
                        edge.target = slots.targets[edge.target];
                    }
                }
                function.issues.extend(hit.issues.iter().copied());
            } else {
                let calls = &syntax[function.file][positions[caller]].calls;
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
                self.functions[caller].incoming = saved.calls(caller).incoming.to_vec();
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
        drop(names);
        check()?;
        if !restored && let Some((session, repo)) = disk {
            session.publish(repo, self, &check);
        }
        if let Some(cache) = cache
            && !reuse.is_some_and(|plan| plan.same_syntax && all_reusable)
        {
            let next =
                Snapshot::capture(self, syntax, exact, previous.as_deref(), &check)?.map(Arc::new);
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
