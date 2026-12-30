//! Read and bind one file. Carry the cache charge back to the ordered scan
//! so parallel queries never count one another's inserts.
use super::{Bindings, BoundFile, Context, FileLang, Input, MAX_FILE_BYTES, WorkingSet};
use crate::dep_graph::call_cache::{CallCache, Observation, Version};
use crate::trace::{PendingCalls, parse_file, source_digest};
use agyrs_core::AstAnalyzer;
use agyrs_core::paths::join_posix;
use agyrs_core::workspace::{FileChangeStamp, read_stamped_text_canonical};
use std::sync::Arc;
use std::time::SystemTime;

pub(super) enum Loaded {
    Ready((BoundFile, WorkingSet), Version),
    Text {
        source: Arc<str>,
        indexed: bool,
        version: Option<Observation>,
        digest: Option<String>,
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
            Self::Text { version, .. } => version.map(|v| v.version),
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
        let started = SystemTime::now();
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
        let read = || read_stamped_text_canonical(&self.path, MAX_FILE_BYTES);
        let Some((cache, id)) = cache.zip(generation) else {
            return Some(Loaded::Text {
                source: read()?.0.into(),
                indexed: false,
                version: None,
                digest: None,
            });
        };
        let observe = |fp, stamp: FileChangeStamp| Observation {
            version: (fp, stamp, id),
            stable_at_read: stamp.is_stable_at(fp, started),
        };
        let bound = |calls: &mut CallCache, live: Observation, digest: Option<&str>| {
            let hit = calls.get_bound(
                &key,
                live,
                digest,
                &cx.resolver,
                declarations_only,
                #[cfg(test)]
                &cache.stats,
            )?;
            Some(Loaded::Ready(hit, live.version))
        };
        let live = observe(fp, stamp);
        let mut calls = cache.graph.calls.lock();
        let verify = !live.stable_at_read || calls.requires_digest(&key);
        if !verify && let Some(hit) = bound(&mut calls, live, None) {
            return Some(hit);
        }
        drop(calls);
        if !verify && let Some(source) = cache.verified_text(&self.path, &key, (fp, stamp), None) {
            return Some(Loaded::Text {
                source,
                indexed: true,
                version: Some(live),
                digest: None,
            });
        }
        let (raw, fp, stamp) = read()?;
        let live = observe(fp, stamp);
        // Only reuse the indexed allocation after comparing the actual contents.
        let (indexed, digest) = if verify {
            let indexed = cache.verified_text(&self.path, &key, (fp, stamp), Some(&raw));
            let digest = indexed
                .as_ref()
                .and_then(|text| cache.graph.calls.lock().get_indexed(&key, text))
                .map_or_else(|| source_digest(&raw), |(_, parsed)| parsed.digest.clone());
            if let Some(hit) = bound(&mut cache.graph.calls.lock(), live, Some(&digest)) {
                return Some(hit);
            }
            (indexed, Some(digest))
        } else {
            (None, None)
        };
        Some(Loaded::Text {
            indexed: indexed.is_some(),
            source: indexed.unwrap_or_else(|| raw.into()),
            version: Some(live),
            digest,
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
        let (source, indexed, version, digest) = match loaded {
            Loaded::Ready(file, _) => return Some(file),
            Loaded::Text {
                source,
                indexed,
                version,
                digest,
            } => (source, indexed, version, digest),
        };
        let key = self.key(cx);
        let cache = cx.cache.as_ref();
        let indexed = indexed.then_some(&source);
        let lines: Vec<_> = source.lines().collect();
        let (revision, parsed) = cache
            .zip(indexed)
            .and_then(|(cache, text)| cache.graph.calls.lock().get_indexed(&key, text))
            .or_else(|| {
                parse_file(
                    analyzer,
                    cache,
                    &self.path,
                    &key,
                    (&source, digest),
                    &lines,
                    pending,
                )
            })?;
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
                && version.is_some_and(|v| v.version.1 != FileChangeStamp::default());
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
