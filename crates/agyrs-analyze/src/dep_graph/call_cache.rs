use super::bindings::Bindings;
use super::resolve::ImportResolver;
use agyrs_core::lang::FileLang;
use agyrs_core::workspace::{FileChangeStamp, FileFingerprint};
use agyrs_core::{CallFunction, CallSite, ImportedModule};
use std::collections::HashMap;
use std::sync::{Arc, Weak};

const MAX_BYTES: usize = 12 * 1024 * 1024;

// A full entry retains the indexed allocation as well as calls and bindings.
// Keep room for syntax when text alone would take more than half the LRU.
pub(crate) const FULL_TEXT_BUDGET: u64 = (MAX_BYTES / 2) as u64;

pub(crate) struct ParsedFile {
    pub digest: String,
    pub source_bytes: usize,
    pub functions: Arc<[CallFunction]>,
    pub utf16_columns: Box<[Option<usize>]>,
    pub partial: bool,
    pub imports: Vec<ImportedModule>,
    /// When present, only the declarations were retained. Preserve the original
    /// entry budget and depth-boundary information without keeping every call.
    pub deferred_calls: Option<Box<[usize]>>,
}

pub(crate) fn declaration(definition: &CallFunction) -> CallFunction {
    CallFunction {
        name: definition.name.clone(),
        owner: definition.owner.clone(),
        in_test: definition.in_test,
        module_scope: definition.module_scope.clone(),
        line: definition.line,
        byte_column0: definition.byte_column0,
        local_scope: definition.local_scope.clone(),
        calls: Vec::new(),
    }
}

pub(crate) fn function_bytes(functions: &[CallFunction]) -> usize {
    let mut bytes = size_of_val(functions);
    for function in functions {
        bytes += function.name.capacity() + function.owner.as_ref().map_or(0, String::capacity);
        bytes += function.calls.capacity() * size_of::<CallSite>();
        for site in &function.calls {
            bytes += site.name.capacity()
                + site.qualifier.as_ref().map_or(0, String::capacity)
                + site.receiver.as_ref().map_or(0, String::capacity);
        }
    }
    bytes
}

pub(crate) fn import_bytes(imports: &[ImportedModule]) -> usize {
    size_of_val(imports)
        + imports
            .iter()
            .map(|imp| {
                imp.specifier.capacity()
                    + imp.kind.capacity()
                    + imp.alias.as_ref().map_or(0, String::capacity)
            })
            .sum::<usize>()
}

impl ParsedFile {
    pub(crate) fn call_count(&self, i: usize) -> usize {
        self.deferred_calls
            .as_ref()
            .map_or_else(|| self.functions[i].calls.len(), |counts| counts[i])
    }

    fn weight(&self) -> usize {
        size_of::<Self>()
            + self.digest.capacity()
            + function_bytes(&self.functions)
            + size_of_val(&*self.utf16_columns)
            + self.deferred_calls.as_deref().map_or(0, size_of_val)
            + import_bytes(&self.imports)
            + (self.imports.capacity() - self.imports.len()) * size_of::<ImportedModule>()
    }
}

pub(crate) type Version = (FileFingerprint, FileChangeStamp, u64);

#[derive(Clone)]
pub(crate) struct BoundFile {
    pub revision: String,
    pub parsed: Arc<ParsedFile>,
    pub bindings: Arc<Bindings>,
    /// Shared or unassigned JS/TS files with potential aliases need their import
    /// clauses again once the trace's entry project is known.
    pub ts_source: Option<Arc<str>>,
}

impl BoundFile {
    pub(crate) fn declarations(&self) -> Self {
        let parsed = &self.parsed;
        Self {
            revision: self.revision.clone(),
            // A previously direct import can acquire a forwarding chain even
            // in a leaf without calls. Re-expand from the same unmodified input.
            bindings: Arc::clone(&self.bindings),
            ts_source: None,
            parsed: Arc::new(ParsedFile {
                digest: parsed.digest.clone(),
                source_bytes: parsed.source_bytes,
                functions: parsed.functions.iter().map(declaration).collect(),
                utf16_columns: parsed.utf16_columns.clone(),
                partial: parsed.partial,
                imports: Vec::new(),
                deferred_calls: Some(parsed.functions.iter().map(|f| f.calls.len()).collect()),
            }),
        }
    }
}

#[cfg(test)]
#[derive(Debug, Default, Clone)]
pub(crate) struct ScanStats {
    pub full_bytes: usize,
    pub bound_hits: usize,
    pub version_misses: usize,
    pub resolver_misses: usize,
    pub rejected: usize,
    pub evicted: usize,
    pub parses: usize,
    pub restored: usize,
}

/// Account once per input, including hits. Evicting stale entries from a
/// different query is not evidence that this working set cannot fit.
#[derive(Default)]
pub(crate) struct WorkingSet {
    bytes: usize,
    rejected: bool,
}

impl WorkingSet {
    pub(crate) fn add(&mut self, charge: Self) {
        self.bytes = self.bytes.saturating_add(charge.bytes);
        self.rejected |= charge.rejected;
    }

    pub(crate) fn under_pressure(&self) -> bool {
        // Another simultaneous scan may have performed the actual evictions.
        // The sum of distinct entries still proves that the set cannot fit.
        self.rejected || self.bytes > MAX_BYTES
    }
}

/// A retention hint only. Never authorizes a syntax or edge cache hit.
pub(crate) struct ScanScope {
    resolver: Weak<ImportResolver>,
    selection: (Option<FileLang>, bool),
    abi: &'static str,
    indexed_bytes: u64,
    started: u64,
    pub compact: bool,
}

struct Entry {
    indexed: Option<Weak<str>>,
    version: Option<Version>,
    resolver: Weak<ImportResolver>,
    file: BoundFile,
    weight: usize,
    last_used: u64,
}

/// Per-repository syntax. The trace linker validates resolved edges separately
/// against the current declarations and expanded bindings.
#[derive(Default)]
pub(crate) struct CallCache {
    entries: HashMap<String, Entry>,
    bytes: usize,
    clock: u64,
    // One hint per language selection and test filter, never per request/path.
    pressure: HashMap<(Option<FileLang>, bool), ScanScope>,
}

impl CallCache {
    pub(crate) fn begin_scan(
        &mut self,
        resolver: &Arc<ImportResolver>,
        family: Option<FileLang>,
        exclude_tests: bool,
        abi: &'static str,
        indexed_bytes: u64,
    ) -> ScanScope {
        let selection = (family, exclude_tests);
        let resolver = Arc::downgrade(resolver);
        // A resolver rebuild or a drop of more than a quarter warrants a
        // fresh full measurement. Keep the reference size across small edits.
        let prior = self.pressure.get(&selection).filter(|old| {
            old.compact
                && old.resolver.ptr_eq(&resolver)
                && old.abi == abi
                && indexed_bytes * 4 >= old.indexed_bytes * 3
        });
        self.clock += 1;
        ScanScope {
            resolver,
            selection,
            abi,
            indexed_bytes: prior.map_or(indexed_bytes, |old| old.indexed_bytes),
            started: self.clock,
            compact: prior.is_some(),
        }
    }

    pub(crate) fn finish_scan(
        &mut self,
        mut scope: ScanScope,
        set: WorkingSet,
        bindings_complete: bool,
    ) {
        // Keep the last completed decision even when it was full. Otherwise a
        // slow query could reinstate pressure after a newer scan cleared it.
        if self
            .pressure
            .get(&scope.selection)
            .is_some_and(|newer| newer.started > scope.started)
        {
            return;
        }
        scope.compact = bindings_complete && (scope.compact || set.under_pressure());
        self.pressure.insert(scope.selection, scope);
    }

    pub(crate) fn get_bound(
        &mut self,
        path: &str,
        version: Version,
        resolver: &Arc<ImportResolver>,
        declarations_only: bool,
        #[cfg(test)] stats: &parking_lot::Mutex<ScanStats>,
    ) -> Option<(BoundFile, WorkingSet)> {
        if version.1 == FileChangeStamp::default() {
            return None;
        }
        let entry = self.hit(path, |entry| {
            #[cfg(test)]
            if entry.version != Some(version) {
                stats.lock().version_misses += 1;
            } else if !entry.resolver.ptr_eq(&Arc::downgrade(resolver)) {
                stats.lock().resolver_misses += 1;
            }
            entry.version == Some(version)
                && entry.resolver.ptr_eq(&Arc::downgrade(resolver))
                && (declarations_only || entry.file.parsed.deferred_calls.is_none())
        })?;
        #[cfg(test)]
        {
            let mut stats = stats.lock();
            stats.bound_hits += 1;
            if entry.file.parsed.deferred_calls.is_none() {
                stats.full_bytes += entry.weight;
            }
        }
        Some((
            entry.file.clone(),
            WorkingSet {
                bytes: entry.weight,
                ..Default::default()
            },
        ))
    }

    fn hit(&mut self, path: &str, matches: impl FnOnce(&Entry) -> bool) -> Option<&Entry> {
        let entry = self.entries.get_mut(path).filter(|entry| matches(entry))?;
        self.clock += 1;
        entry.last_used = self.clock;
        Some(entry)
    }

    pub(crate) fn get_indexed(
        &mut self,
        path: &str,
        text: &Arc<str>,
    ) -> Option<(String, Arc<ParsedFile>)> {
        // A forced refresh can publish different text with the same metadata.
        let entry = self.hit(path, |entry| {
            entry
                .indexed
                .as_ref()
                .is_some_and(|saved| saved.ptr_eq(&Arc::downgrade(text)))
        })?;
        Some((entry.file.revision.clone(), Arc::clone(&entry.file.parsed)))
    }

    pub(crate) fn get(&mut self, path: &str, rev: &str) -> Option<Arc<ParsedFile>> {
        let entry = self.hit(path, |entry| {
            entry.file.revision == rev && entry.file.parsed.deferred_calls.is_none()
        })?;
        Some(Arc::clone(&entry.file.parsed))
    }

    pub(crate) fn insert(
        &mut self,
        path: &str,
        indexed: Option<&Arc<str>>,
        version: Option<Version>,
        resolver: &Arc<ImportResolver>,
        file: BoundFile,
        #[cfg(test)] stats: &parking_lot::Mutex<ScanStats>,
    ) -> WorkingSet {
        let weight = file.parsed.weight()
            + file.bindings.link_weight()
            + file.ts_source.as_ref().map_or(0, |source| source.len())
            + size_of::<Entry>()
            + path.len()
            + file.revision.len();
        if weight > MAX_BYTES / 4 {
            #[cfg(test)]
            {
                let mut stats = stats.lock();
                stats.rejected += 1;
                if file.parsed.deferred_calls.is_none() {
                    stats.full_bytes += weight;
                }
            }
            return WorkingSet {
                bytes: weight,
                rejected: true,
            };
        }
        // Weak<str> keeps the allocation alive even after the catalog drops its
        // last strong reference. Charge it to this LRU or cache only the syntax.
        // The TS source, when retained, already accounts for the same allocation.
        let indexed =
            indexed.filter(|text| file.ts_source.is_some() || weight + text.len() <= MAX_BYTES / 4);
        let weight = weight
            + indexed
                .filter(|_| file.ts_source.is_none())
                .map_or(0, |text| text.len());
        #[cfg(test)]
        if file.parsed.deferred_calls.is_none() {
            stats.lock().full_bytes += weight;
        }
        if let Some(old) = self.entries.remove(path) {
            self.bytes -= old.weight;
        }
        if self.bytes + weight > MAX_BYTES {
            let mut excess = self.bytes + weight - MAX_BYTES * 3 / 4;
            let mut costs: Vec<_> = self
                .entries
                .values()
                .map(|entry| (entry.last_used, entry.weight))
                .collect();
            costs.sort_unstable();
            let mut cutoff = 0;
            for (age, bytes) in costs {
                cutoff = age;
                self.bytes -= bytes;
                excess = excess.saturating_sub(bytes);
                if excess == 0 {
                    break;
                }
            }
            #[cfg(test)]
            let before = self.entries.len();
            self.entries.retain(|_, entry| entry.last_used > cutoff);
            #[cfg(test)]
            {
                stats.lock().evicted += before - self.entries.len();
            }
        }
        self.clock += 1;
        self.bytes += weight;
        self.entries.insert(
            path.to_owned(),
            Entry {
                indexed: indexed.map(Arc::downgrade),
                version,
                resolver: Arc::downgrade(resolver),
                file,
                weight,
                last_used: self.clock,
            },
        );
        WorkingSet {
            bytes: weight,
            rejected: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_set_can_overflow_when_another_scan_performs_the_evictions() {
        let mut scan = WorkingSet::default();
        for _ in 0..5 {
            scan.add(WorkingSet {
                bytes: MAX_BYTES / 4,
                ..Default::default()
            });
        }
        assert!(scan.under_pressure());
    }
}
