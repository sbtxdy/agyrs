//! Borrow indexed text or own a disk read until this file's extraction finishes.
use super::{FileAstCache, FileChangeStamp, FileFingerprint, lexical_ast_cache_key};
use crate::encoding::normalize_crlf_cow;
use crate::workspace::{IndexedDecodeKind, IndexedFile, catalog::read_stamped_source};
use crate::{AstAnalyzer, AstBundleRequest, ImportedModule};
use std::borrow::Cow;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

/// One canonical file version. The normalized buffer lives only for this
/// extraction, even when many indexed files are waiting in a parallel batch.
pub struct SourceSnapshot<'a> {
    cache: &'a FileAstCache,
    path: &'a Path,
    raw: Cow<'a, str>,
    normalized: OnceLock<Option<String>>,
    fingerprint: FileFingerprint,
    stamp: FileChangeStamp,
    stable_at_read: bool,
    plain_utf8: bool,
    token: u64,
}

pub(super) enum BundleInput<'a> {
    Lexical(&'a str),
    Canonical(&'a str),
    Snapshot(&'a SourceSnapshot<'a>),
}

impl BundleInput<'_> {
    pub(super) fn normalized(&self) -> &str {
        match self {
            Self::Lexical(text) | Self::Canonical(text) => text,
            Self::Snapshot(source) => source.normalized(),
        }
    }

    pub(super) fn expected_stamp(&self) -> Option<FileChangeStamp> {
        match self {
            Self::Snapshot(source)
                if !source.stable_at_read && source.stamp != FileChangeStamp::default() =>
            {
                Some(source.stamp)
            }
            _ => None,
        }
    }
}

impl SourceSnapshot<'_> {
    pub fn path(&self) -> &Path {
        self.path
    }

    pub fn is_plain_utf8(&self) -> bool {
        self.plain_utf8
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }

    pub fn normalized(&self) -> &str {
        self.normalized
            .get_or_init(|| match normalize_crlf_cow(&self.raw) {
                Cow::Borrowed(_) => None,
                Cow::Owned(text) => Some(text),
            })
            .as_deref()
            .unwrap_or(&self.raw)
    }

    pub fn version(&self) -> (FileFingerprint, FileChangeStamp) {
        (self.fingerprint, self.stamp)
    }

    /// Only trusted reads may be reused by metadata on the next graph scan.
    pub fn stamp_stable_at_read(&self) -> bool {
        self.stable_at_read
    }

    /// Keep the actual stamp for graph validation. An ambiguous publication
    /// must use the full-text verification path, even if parsing took seconds.
    pub fn imports(&self, analyzer: &dyn AstAnalyzer) -> Arc<[ImportedModule]> {
        let stamp = if self.stable_at_read {
            self.stamp
        } else {
            FileChangeStamp::default()
        };
        self.cache
            .compute_bundle(
                self.path,
                BundleInput::Snapshot(self),
                analyzer,
                AstBundleRequest::IMPORTS,
                (self.token, self.fingerprint, stamp),
            )
            .imports
            .unwrap_or_default()
    }
}

impl FileAstCache {
    /// Only read the original catalog path. A parent may have become a
    /// junction even when the leaf still passes the regular-file probe.
    pub fn read_source_canonical<'a>(
        &'a self,
        path: &'a Path,
        limit: u64,
    ) -> Option<SourceSnapshot<'a>> {
        let token = self.read_token();
        let started = SystemTime::now();
        let source = read_stamped_source(path, limit)?;
        Some(SourceSnapshot {
            cache: self,
            path,
            raw: Cow::Owned(source.raw),
            normalized: OnceLock::new(),
            fingerprint: source.fingerprint,
            stamp: source.stamp,
            stable_at_read: source.stamp.is_stable_at(source.fingerprint, started),
            plain_utf8: source.plain_utf8,
            token,
        })
    }

    /// The token must predate the catalog read. Never promote an ambiguous
    /// indexed read based on its age at query time.
    pub fn indexed_source<'a>(
        &'a self,
        file: &'a IndexedFile,
        token: u64,
        live: (FileFingerprint, FileChangeStamp),
    ) -> Option<SourceSnapshot<'a>> {
        if !file.stamp_stable_at_read
            || file.stamp == FileChangeStamp::default()
            || (file.fingerprint, file.stamp) != live
        {
            return None;
        }
        let raw = file.text.as_deref()?;
        // Another file in this batch may already have invalidated the shard.
        // Restart from disk with a pre-read token instead of retagging old RAM.
        let key = lexical_ast_cache_key(&file.abs_path);
        if self.shard_for_key(&key).lock().invalidated_at > token {
            return None;
        }
        Some(SourceSnapshot {
            cache: self,
            path: &file.abs_path,
            raw: Cow::Borrowed(raw),
            normalized: OnceLock::new(),
            fingerprint: file.fingerprint,
            stamp: file.stamp,
            stable_at_read: true,
            plain_utf8: file.decode_kind == IndexedDecodeKind::Utf8
                && file.fingerprint.len == raw.len() as u64,
            token,
        })
    }
}
