//! Reconcile retained postings and file versions with a fresh walk before merging catalogs.

use super::super::catalog::{WalkedCatalogFile, decode_indexed_file};
use super::{FileChangeStamp, FileFingerprint, IndexedDecodeKind, IndexedFile};
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Only edit the detached snapshot. The merge invalidates stale parses and performs
/// any required content load on the same path used for ordinary fingerprint changes.
pub(super) fn retained_files(
    files: &[WalkedCatalogFile],
    previous: &mut HashMap<String, (IndexedFile, Option<usize>)>,
    after_idle: bool,
) -> u64 {
    let reads = AtomicU64::new(0);
    let updates: Vec<_> = files
        .par_iter()
        .filter_map(|file| {
            let (old, _) = previous.get(&file.rel_posix)?;
            if old.fingerprint != FileFingerprint::INVALID && old.fingerprint != file.fingerprint {
                return None;
            }
            let comparable = old.text.is_some() || old.decode_kind == IndexedDecodeKind::Binary;
            if !comparable && !after_idle {
                return None;
            }
            let stale = (
                &file.rel_posix,
                FileFingerprint::INVALID,
                FileChangeStamp::default(),
            );
            if old.fingerprint == file.fingerprint && old.stamp != FileChangeStamp::default() {
                // A matching length and mtime alone cannot detect a restored timestamp.
                return (FileChangeStamp::probe_regular_file(&file.abs_path)
                    != Some((file.fingerprint, old.stamp)))
                .then_some(stale);
            }
            if !comparable {
                // After an idle gap, an unverified metadata-only entry may have a stale parse.
                // Do not read its contents merely to extend the search scope.
                return Some(stale);
            }
            reads.fetch_add(1, Ordering::Relaxed);
            let current =
                decode_indexed_file(&file.abs_path, &file.rel_posix, file.fingerprint.len);
            if current.fingerprint == Some(file.fingerprint)
                && current.decode_kind == old.decode_kind
                && current.text == old.text
            {
                Some((&file.rel_posix, file.fingerprint, current.stamp))
            } else {
                Some(stale)
            }
        })
        .collect();
    for (rel, fingerprint, stamp) in updates {
        if let Some((old, _)) = previous.get_mut(rel) {
            old.fingerprint = fingerprint;
            old.stamp = stamp;
        }
    }
    reads.into_inner()
}
