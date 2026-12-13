use agyrs_core::{CallGraphFile, ImportedModule};
use std::collections::HashMap;
use std::sync::Arc;

const MAX_BYTES: usize = 12 * 1024 * 1024;

pub(crate) struct ParsedFile {
    pub graph: CallGraphFile,
    pub imports: Vec<ImportedModule>,
}

impl ParsedFile {
    fn weight(&self) -> usize {
        let mut bytes = size_of::<Self>()
            + self.graph.functions.capacity() * size_of::<agyrs_core::CallFunction>()
            + self.graph.module_calls.capacity() * size_of::<agyrs_core::CallSite>()
            + self.imports.capacity() * size_of::<ImportedModule>();
        for function in &self.graph.functions {
            bytes += function.name.capacity() + function.owner.as_ref().map_or(0, String::capacity);
            bytes += function.calls.capacity() * size_of::<agyrs_core::CallSite>();
        }
        let calls = self
            .graph
            .functions
            .iter()
            .flat_map(|function| &function.calls);
        for site in calls.chain(&self.graph.module_calls) {
            bytes += site.name.capacity() + site.qualifier.as_ref().map_or(0, String::capacity);
        }
        bytes
            + self
                .imports
                .iter()
                .map(|imp| {
                    imp.specifier.capacity()
                        + imp.kind.capacity()
                        + imp.alias.as_ref().map_or(0, String::capacity)
                })
                .sum::<usize>()
    }
}

struct Entry {
    revision: String,
    parsed: Arc<ParsedFile>,
    weight: usize,
    last_used: u64,
}

/// Per-repository syntax only. Re-link on every query so alias, manifest and
/// cross-file definition changes cannot leave stale resolved edges behind.
#[derive(Default)]
pub(crate) struct CallCache {
    entries: HashMap<String, Entry>,
    bytes: usize,
    clock: u64,
}

impl CallCache {
    pub(crate) fn get(&mut self, path: &str, rev: &str) -> Option<Arc<ParsedFile>> {
        let entry = self
            .entries
            .get_mut(path)
            .filter(|entry| entry.revision == rev)?;
        self.clock += 1;
        entry.last_used = self.clock;
        Some(Arc::clone(&entry.parsed))
    }

    pub(crate) fn insert(&mut self, path: &str, revision: &str, parsed: Arc<ParsedFile>) {
        let weight = parsed.weight() + size_of::<Entry>() + path.len() + revision.len();
        if weight > MAX_BYTES / 4 {
            return;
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
            self.entries.retain(|_, entry| entry.last_used > cutoff);
        }
        self.clock += 1;
        self.bytes += weight;
        self.entries.insert(
            path.to_owned(),
            Entry {
                revision: revision.to_owned(),
                parsed,
                weight,
                last_used: self.clock,
            },
        );
    }
}
