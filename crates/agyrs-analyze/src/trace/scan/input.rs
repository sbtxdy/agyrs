//! Read and bind one file. Carry the cache charge back to the ordered scan
//! so parallel queries never count one another's inserts.
use super::{Bindings, BoundFile, Context, FileLang, Input, MAX_FILE_BYTES, WorkingSet};
use crate::dep_graph::call_cache::Version;
use crate::trace::{PendingCalls, parse_file};
use agyrs_core::AstAnalyzer;
use agyrs_core::paths::{canonicalize_best_effort, join_posix};
use agyrs_core::workspace::{FileChangeStamp, read_stamped_text_auto_gb};
use std::sync::Arc;

pub(super) enum Loaded {
    Ready((BoundFile, WorkingSet), Version),
    Text {
        source: Arc<str>,
        indexed: bool,
        version: Option<Version>,
    },
}

impl Loaded {
    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::Ready((file, _), _) => file.parsed.source_bytes,
            Self::Text { source, .. } => source.len(),
        }
    }

    pub(super) fn reliable_version(&self) -> Option<Version> {
        match self {
            Self::Ready(_, version) => Some(*version),
            Self::Text { version, .. } => *version,
        }
        .filter(|v| v.1 != FileChangeStamp::default())
    }
}

impl Input {
    fn key<'a>(&'a self, cx: &Context) -> std::borrow::Cow<'a, str> {
        match cx.cache.as_ref() {
            Some(cache) if !cache.prefix.is_empty() => {
                join_posix(&cache.prefix, &self.relative).into()
            }
            _ => self.relative.as_str().into(),
        }
    }

    pub(super) fn read(&self, cx: &Context, declarations_only: bool) -> Option<Loaded> {
        let cache = cx.cache.as_ref();
        let key = self.key(cx);
        let (fp, stamp) = FileChangeStamp::probe_regular_file(&self.path)?;
        if fp.len > MAX_FILE_BYTES {
            return None;
        }
        // A disk walk can still have an indexed version. Without it, compare
        // the text identity or revision instead of trusting a shared sentinel.
        let generation = self.catalog_version.or_else(|| {
            let state = cache?.repo.read_state();
            Some(state.files.get(*state.path_to_idx.get(&*key)?)?.version)
        });
        let version = generation.map(|id| (fp, stamp, id));
        if let Some(cache) = cache
            && let Some(version) = version
        {
            if let Some(hit) = cache.graph.calls.lock().get_bound(
                &key,
                version,
                &cx.resolver,
                declarations_only,
                #[cfg(test)]
                &cache.stats,
            ) {
                return Some(Loaded::Ready(hit, version));
            }
            if let Some(source) = cache.verified_text(&self.path, &key, version) {
                return Some(Loaded::Text {
                    source,
                    indexed: true,
                    version: Some(version),
                });
            }
        }
        // A directory in the catalog could have been replaced by a junction.
        if canonicalize_best_effort(&self.path) != self.path {
            return None;
        }
        let (source, fp, stamp) = read_stamped_text_auto_gb(&self.path, MAX_FILE_BYTES)?;
        Some(Loaded::Text {
            source: source.into(),
            indexed: false,
            version: generation.map(|id| (fp, stamp, id)),
        })
    }

    pub(super) fn parse(
        &self,
        cx: &Context,
        analyzer: &dyn AstAnalyzer,
        loaded: Loaded,
        declarations_only: bool,
        pending: Option<&PendingCalls>,
    ) -> Option<(BoundFile, WorkingSet)> {
        let (source, indexed, version) = match loaded {
            Loaded::Ready(file, _) => return Some(file),
            Loaded::Text {
                source,
                indexed,
                version,
            } => (source, indexed, version),
        };
        let key = self.key(cx);
        let cache = cx.cache.as_ref();
        let indexed = indexed.then_some(&source);
        let lines: Vec<_> = source.lines().collect();
        let (revision, parsed) = cache
            .zip(indexed)
            .and_then(|(cache, text)| cache.graph.calls.lock().get_indexed(&key, text))
            .or_else(|| parse_file(analyzer, cache, &self.path, &key, &source, &lines, pending))?;
        let mut bindings =
            Bindings::collect(&self.relative, &lines, &parsed.imports, Some(&cx.resolver));
        if self.family == FileLang::Rust {
            bindings.bind_inline_aliases(&parsed.imports, &parsed.functions);
        }
        bindings.bind_namespace_members(&parsed.functions);
        let file = BoundFile {
            revision,
            ts_source: cx
                .resolver
                .needs_ts_project(&self.relative, &parsed.imports)
                .then(|| Arc::clone(&source)),
            parsed,
            bindings: Arc::new(bindings),
        };
        let charge = if let Some(cache) = cache {
            let compact = declarations_only
                && file.ts_source.is_none()
                && version.is_some_and(|(_, stamp, _)| stamp != FileChangeStamp::default());
            // This request retains its parse. Forward traces visit a subset of
            // these calls, and large reverse traces can replay linked edges.
            let (cached, indexed) = if compact {
                (file.declarations(), None)
            } else {
                (file.clone(), indexed)
            };
            cache.graph.calls.lock().insert(
                &key,
                indexed,
                version,
                &cx.resolver,
                cached,
                #[cfg(test)]
                &cache.stats,
            )
        } else {
            WorkingSet::default()
        };
        Some((file, charge))
    }
}
