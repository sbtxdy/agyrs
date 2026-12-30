//! A compact snapshot drops call sites. Keep the Rust lookup keys, including
//! misses and ambiguous calls, so edits can also invalidate potential edges.
use super::{CallFunction, FileInputs, FileLang, Graph, MAX_LINK_BYTES, Snapshot};
use agyrs_core::CallDispatch;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

// Only a negative result authorizes reuse. Collisions cost extra relinking.
fn key(name: &str) -> u32 {
    let mut hash = DefaultHasher::new();
    name.hash(&mut hash);
    hash.finish() as u32
}

pub(super) struct Lookups(Box<[Box<[u32]>]>);

impl Lookups {
    pub(super) fn capture(
        graph: &Graph,
        syntax: &[Arc<[CallFunction]>],
        previous: Option<&Snapshot>,
        bytes: &mut usize,
        check: &impl Fn() -> Result<(), String>,
    ) -> Result<Option<Self>, String> {
        if !graph.sources.iter().any(|s| s.family == FileLang::Rust) {
            return Ok(None);
        }
        let mut weight = *bytes + syntax.len() * size_of::<Box<[u32]>>();
        let mut files = Vec::with_capacity(syntax.len());
        let mut offset = 0;
        for (i, (source, functions)) in graph.sources.iter().zip(syntax).enumerate() {
            check()?;
            let nodes = &graph.functions[offset..offset + functions.len()];
            offset += functions.len();
            let names = if source.family != FileLang::Rust || !nodes.iter().any(|f| f.has_calls) {
                Box::default()
            } else if source.deferred {
                // link loads every deferred file with a non-reusable caller.
                // The remaining ones used the same file order and bindings.
                let Some(saved) = previous.and_then(|s| s.lookups.as_ref()?.0.get(i)) else {
                    return Ok(None);
                };
                saved.clone()
            } else {
                let mut keys = Vec::new();
                for site in functions.iter().flat_map(|f| &f.calls) {
                    let Ok(name) = source.call_name(site) else {
                        continue;
                    };
                    keys.push(key(name));
                    if site.dispatch == CallDispatch::Constructor {
                        keys.push(key(&format!("new {name}")));
                    }
                }
                keys.sort_unstable();
                keys.dedup();
                keys.into_boxed_slice()
            };
            weight += size_of_val(&*names);
            if weight > MAX_LINK_BYTES {
                return Ok(None);
            }
            files.push(names);
        }
        *bytes = weight;
        Ok(Some(Self(files.into_boxed_slice())))
    }
}

pub(super) fn same_declaration(a: &CallFunction, b: &CallFunction) -> bool {
    a.name == b.name
        && a.owner == b.owner
        && a.local_scope == b.local_scope
        && a.module_scope == b.module_scope
}

// Match only unchanged runs outside the edit. Never infer an identity from
// a name alone, including for duplicate or nested functions.
fn unchanged(old: &[CallFunction], new: &[CallFunction]) -> (usize, usize) {
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(a, b)| same_declaration(a, b))
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| same_declaration(a, b))
        .count();
    (prefix, suffix)
}

#[derive(Default)]
pub(super) struct Changes {
    names: HashSet<u32>,
    pub(super) shifted: bool,
}

impl Changes {
    pub(super) fn compare(&mut self, old: &[CallFunction], new: &[CallFunction]) {
        self.shifted |= old.len() != new.len();
        let (prefix, suffix) = unchanged(old, new);
        for file in [old, new] {
            for f in &file[prefix..file.len() - suffix] {
                self.names.insert(key(&f.name));
                if f.name == "constructor"
                    && let Some(class) = &f.owner
                {
                    self.names.insert(key(&format!("new {class}")));
                }
            }
        }
    }

    pub(super) fn invalidate(
        &self,
        lookups: Option<&Lookups>,
        syntax: &[Arc<[CallFunction]>],
        mask: &mut [bool],
    ) -> Option<()> {
        if self.names.is_empty() {
            return Some(());
        }
        let mut offset = 0;
        for (keys, functions) in lookups?.0.iter().zip(syntax) {
            // A single insertion, removal or rename usually changes one or two keys.
            let affected = if self.names.len() <= 2 {
                self.names.iter().any(|k| keys.binary_search(k).is_ok())
            } else {
                keys.iter().any(|k| self.names.contains(k))
            };
            if affected {
                mask[offset..offset + functions.len()].fill(false);
            }
            offset += functions.len();
        }
        Some(())
    }
}

// Outgoing edges use old slots for both ends. Callers are read in the new
// order, targets are translated back into it. Incoming edges are rebuilt.
pub(super) struct Slots {
    pub(super) callers: Vec<usize>,
    pub(super) targets: Vec<usize>,
}

impl Slots {
    pub(super) fn build(
        snapshot: &Snapshot,
        files: &[FileInputs],
        syntax: &[Arc<[CallFunction]>],
        mask: &[bool],
    ) -> Option<Self> {
        let mut callers = Vec::with_capacity(mask.len());
        let mut targets = Vec::with_capacity(snapshot.callers.len());
        for (saved, current) in files.iter().zip(syntax) {
            let old = &saved.syntax;
            let old_start = targets.len();
            let new_start = callers.len();
            let new_end = new_start + current.len();
            if old.len() == current.len() && mask[new_start..new_end].iter().any(|&keep| keep) {
                callers.extend(old_start..old_start + old.len());
                targets.extend(new_start..new_end);
            } else {
                // Only unchanged declarations can still be targets of old
                // edges, even when a second edit renamed a function in place.
                let (prefix, suffix) = unchanged(old, current);
                callers.resize(new_end, usize::MAX);
                targets.extend(new_start..new_start + prefix);
                targets.resize(old_start + old.len() - suffix, usize::MAX);
                targets.extend(new_end - suffix..new_end);
            }
        }
        for (&keep, &caller) in mask.iter().zip(&callers) {
            if keep
                && (caller == usize::MAX
                    || snapshot
                        .calls(caller)
                        .outgoing
                        .iter()
                        .any(|e| targets[e.target] == usize::MAX))
            {
                return None;
            }
        }
        Some(Self { callers, targets })
    }
}
