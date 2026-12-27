//! Search-content coverage for bounded initial workspace index builds.

use super::repo::{IndexedDecodeKind, MAX_INDEXED_FILE_BYTES};
use super::sync::{batch_update_trigrams_on_sync_pool, estimate_file_index_bytes};
use super::{RepoHandle, RepoState};
use crate::lang::{MAKEFILE_GLOBS, is_makefile_name, resolve_file_type_globs};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_TRACKED_SCOPES: usize = 64;

/// A search subtree and file-type restriction satisfied by one partial content index.
/// File types share the search parser's canonical glob expansion. The loader may
/// conservatively retain extra files; the query still applies its full matcher.
#[derive(Clone)]
pub struct SearchContentScope {
    sub_prefix: String,
    file_type: Option<String>,
    names: ScopeNames,
    last_used: Arc<AtomicU64>,
}

#[derive(Clone)]
enum ScopeNames {
    All,
    Makefiles,
    Extensions(Vec<String>),
}

impl SearchContentScope {
    pub fn new(sub_prefix: &str, file_type: Option<&str>) -> Result<Self, String> {
        // Do not turn a basename filter into a full content index. Keep the
        // conservative fallback for unknown patterns that require a full matcher.
        let names = match resolve_file_type_globs(file_type)? {
            Some(patterns) if patterns == MAKEFILE_GLOBS => ScopeNames::Makefiles,
            Some(patterns) => patterns
                .iter()
                .map(|p| {
                    p.strip_prefix("*.")
                        .filter(|ext| {
                            !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                        })
                        .map(str::to_owned)
                })
                .collect::<Option<Vec<_>>>()
                .map_or(ScopeNames::All, ScopeNames::Extensions),
            None => ScopeNames::All,
        };
        Ok(Self {
            sub_prefix: sub_prefix.to_owned(),
            file_type: file_type.map(str::to_owned),
            names,
            last_used: Arc::default(),
        })
    }

    fn touch(&self) {
        static CLOCK: AtomicU64 = AtomicU64::new(1);
        self.last_used
            .store(CLOCK.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
    }

    pub fn covers(&self, prefix: &str, file_type: Option<&str>) -> bool {
        if prefix != self.sub_prefix && !self.contains_path(prefix) {
            return false;
        }
        if matches!(self.names, ScopeNames::All) || self.file_type.as_deref() == file_type {
            return true;
        }
        // The same glob expansion covers aliases, case, and overlapping types such
        // as ts (including tsx). Compare expansions only when the common raw key differs.
        let Ok(Some(patterns)) = resolve_file_type_globs(file_type) else {
            return false;
        };
        match &self.names {
            ScopeNames::All => true,
            ScopeNames::Makefiles => patterns
                .iter()
                .all(|p| MAKEFILE_GLOBS.contains(&p.as_str())),
            ScopeNames::Extensions(extensions) => patterns.iter().all(|p| {
                p.strip_prefix("*.")
                    .is_some_and(|ext| extensions.iter().any(|s| s == ext))
            }),
        }
    }

    fn is_unrestricted(&self) -> bool {
        self.sub_prefix.is_empty() && matches!(self.names, ScopeNames::All)
    }

    fn contains_path(&self, path: &str) -> bool {
        self.sub_prefix.is_empty()
            || path
                .strip_prefix(&self.sub_prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    }

    pub(super) fn matches(&self, path: &str) -> bool {
        if !self.contains_path(path) {
            return false;
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        match &self.names {
            ScopeNames::All => true,
            ScopeNames::Makefiles => is_makefile_name(name),
            ScopeNames::Extensions(extensions) => name.rsplit_once('.').is_some_and(|(_, ext)| {
                !ext.is_ascii() || extensions.iter().any(|s| ext.eq_ignore_ascii_case(s))
            }),
        }
    }
}

impl RepoState {
    pub fn covers_search_content(&self, prefix: &str, file_type: Option<&str>) -> bool {
        if self.content_loaded {
            return true;
        }
        if let Some(scope) = self
            .search_scopes
            .iter()
            .find(|s| s.covers(prefix, file_type))
        {
            scope.touch();
            return true;
        }
        false
    }

    /// An empty list means full content coverage. Bound the cost of checking scopes on
    /// each file change when a session keeps visiting unrelated subtrees.
    pub(super) fn extended_search_scopes(
        &mut self,
        requested: &[SearchContentScope],
        max_bytes: usize,
    ) -> Vec<SearchContentScope> {
        if self.content_loaded || requested.is_empty() {
            return Vec::new();
        }
        let mut scopes = self.search_scopes.clone();
        if self.covers_request(requested) {
            return scopes;
        }
        for next in requested {
            if let Some(scope) = scopes
                .iter()
                .find(|s| s.covers(&next.sub_prefix, next.file_type.as_deref()))
            {
                scope.touch();
                continue;
            }
            scopes.retain(|s| !next.covers(&s.sub_prefix, s.file_type.as_deref()));
            next.touch();
            scopes.push(next.clone());
        }
        self.trim_scopes(&mut scopes, requested, max_bytes);
        scopes
    }

    /// Keep every scope in this request. Evict old coverage, its text and its
    /// postings together; publishing an empty list would request a full build.
    fn trim_scopes(
        &mut self,
        scopes: &mut Vec<SearchContentScope>,
        requested: &[SearchContentScope],
        max_bytes: usize,
    ) {
        let Some(index) = self.trigrams.as_ref() else {
            return;
        };
        let pinned = |scope: &SearchContentScope| {
            requested
                .iter()
                .any(|next| scope.covers(&next.sub_prefix, next.file_type.as_deref()))
        };
        let mut projected = self.content_bytes.saturating_add(index.approx_bytes());
        for file in &self.files {
            if file.decode_kind == IndexedDecodeKind::Unloaded
                && file.fingerprint.len <= MAX_INDEXED_FILE_BYTES
                && requested.iter().any(|s| s.matches(&file.rel_posix))
            {
                projected = projected.saturating_add(estimate_file_index_bytes(
                    file.fingerprint.len as usize,
                    None,
                ));
            }
        }
        if scopes.len() <= MAX_TRACKED_SCOPES && projected <= max_bytes {
            return;
        }
        scopes.sort_by_cached_key(|s| (pinned(s), s.last_used.load(Ordering::Relaxed)));
        // Only removing the last covering scope frees a file's text and postings.
        let mut freed = vec![0usize; scopes.len()];
        if projected > max_bytes {
            for file in &self.files {
                if let Some(text) = &file.text
                    && let Some(last) = scopes.iter().rposition(|s| s.matches(&file.rel_posix))
                {
                    let cost = estimate_file_index_bytes(
                        text.len(),
                        Some(index.file_trigram_count(file.id)),
                    );
                    freed[last] = freed[last].saturating_add(cost);
                }
            }
        }
        let mut remove = 0;
        for (scope, bytes) in scopes.iter().zip(freed) {
            if pinned(scope)
                || (scopes.len() - remove <= MAX_TRACKED_SCOPES && projected <= max_bytes)
            {
                break;
            }
            remove += 1;
            projected = projected.saturating_sub(bytes);
        }
        if remove == 0 {
            return;
        }
        scopes.drain(..remove);
        self.search_scopes.retain(|old| {
            scopes
                .iter()
                .any(|s| s.covers(&old.sub_prefix, old.file_type.as_deref()))
        });
        let mut ids = Vec::new();
        for file in &mut self.files {
            if file.decode_kind == IndexedDecodeKind::Unloaded
                || scopes.iter().any(|scope| scope.matches(&file.rel_posix))
            {
                continue;
            }
            if let Some(text) = file.text.take() {
                self.content_bytes -= text.len();
                ids.push(file.id);
            }
            file.decode_kind = IndexedDecodeKind::Unloaded;
        }
        self.trigrams = self
            .trigrams
            .take()
            .map(|tri| batch_update_trigrams_on_sync_pool(tri, ids, Vec::new()));
        self.refresh_decode_skip_indices();
        // Readers can observe this trimmed state before the new scope finishes loading.
        self.content_generation += 1;
    }

    pub(super) fn covers_request(&self, scopes: &[SearchContentScope]) -> bool {
        self.content_loaded
            || (!scopes.is_empty()
                && scopes
                    .iter()
                    .all(|s| self.covers_search_content(&s.sub_prefix, s.file_type.as_deref())))
    }
}

impl RepoHandle {
    /// Extend coverage across batches and reuse decoded files and their postings.
    pub fn sync_search_scopes(&self, scopes: &[SearchContentScope]) {
        if scopes.iter().any(SearchContentScope::is_unrestricted) {
            self.sync_if_needed(true);
        } else {
            self.sync_content(!scopes.is_empty(), scopes);
        }
    }
}
