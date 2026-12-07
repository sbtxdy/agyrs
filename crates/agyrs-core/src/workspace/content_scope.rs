//! Search-content coverage for bounded initial workspace index builds.

use super::{RepoHandle, RepoState};

/// A search subtree and file-type restriction satisfied by one partial content index.
/// File types share the search parser's canonical glob expansion. The loader may
/// conservatively retain extra files; the query still applies its full matcher.
#[derive(Clone)]
pub struct SearchContentScope {
    sub_prefix: String,
    file_type: Option<String>,
    extensions: Vec<String>,
}

impl SearchContentScope {
    pub fn new(sub_prefix: &str, file_type: Option<&str>) -> Result<Self, String> {
        // Current file types expand to simple ASCII extension globs. If a future
        // type has a more general glob, keep all names in scope for the query matcher.
        let patterns = crate::lang::resolve_file_type_globs(file_type)?.unwrap_or_default();
        let extensions = patterns
            .iter()
            .map(|p| {
                p.strip_prefix("*.")
                    .filter(|ext| !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        Ok(Self {
            sub_prefix: sub_prefix.to_owned(),
            file_type: file_type.map(str::to_owned),
            extensions,
        })
    }

    pub fn covers(&self, prefix: &str, file_type: Option<&str>) -> bool {
        if prefix != self.sub_prefix && !self.contains_path(prefix) {
            return false;
        }
        if self.extensions.is_empty() || self.file_type.as_deref() == file_type {
            return true;
        }
        // The same glob expansion covers aliases, case, and overlapping types such
        // as ts (including tsx). Compare expansions only when the common raw key differs.
        crate::lang::resolve_file_type_globs(file_type).is_ok_and(|globs| {
            globs.is_some_and(|patterns| {
                patterns.iter().all(|p| {
                    p.strip_prefix("*.")
                        .is_some_and(|ext| self.extensions.iter().any(|s| s == ext))
                })
            })
        })
    }

    fn is_unrestricted(&self) -> bool {
        self.sub_prefix.is_empty() && self.extensions.is_empty()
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
        if self.extensions.is_empty() {
            return true;
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        name.rsplit_once('.').is_some_and(|(_, ext)| {
            !ext.is_ascii() || self.extensions.iter().any(|s| ext.eq_ignore_ascii_case(s))
        })
    }
}

impl RepoState {
    pub fn covers_search_content(&self, prefix: &str, file_type: Option<&str>) -> bool {
        self.content_loaded
            || self
                .search_scopes
                .iter()
                .any(|s| s.covers(prefix, file_type))
    }

    /// An empty list means full content coverage. Bound the cost of checking scopes on
    /// each file change when a session keeps visiting unrelated subtrees.
    pub(super) fn extended_search_scopes(
        &self,
        requested: &[SearchContentScope],
    ) -> Vec<SearchContentScope> {
        const MAX_TRACKED_SCOPES: usize = 64;
        if self.content_loaded || requested.is_empty() {
            return Vec::new();
        }
        let mut scopes = self.search_scopes.clone();
        for next in requested {
            if scopes
                .iter()
                .any(|s| s.covers(&next.sub_prefix, next.file_type.as_deref()))
            {
                continue;
            }
            scopes.retain(|s| !next.covers(&s.sub_prefix, s.file_type.as_deref()));
            scopes.push(next.clone());
        }
        if scopes.len() > MAX_TRACKED_SCOPES {
            scopes.clear();
        }
        scopes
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
