//! Recheck directory membership and retained file versions around catalog refreshes.

use super::super::RepoState;
use super::super::catalog::{WalkedCatalogFile, decode_indexed_file, directory_mtime};
use super::{FileChangeStamp, FileFingerprint, IndexedDecodeKind, IndexedFile, RepoHandle};
use crate::git::resolve_git_dirs_from_entry;
use crate::ignore_rules::STANDARD_IGNORE_FILENAMES;
use crate::paths::find_git_root;
use rayon::prelude::*;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// One completed, unwatched walk, passed between stages of the same request.
/// Directory clocks establish membership only. Readers still verify file contents.
pub struct SyncedCatalog {
    directories: Arc<[(PathBuf, i128)]>,
    rules: Vec<DirectoryRules>,
    same_directories: bool,
}

#[derive(PartialEq)]
struct DirectoryRules {
    directory: PathBuf,
    files: Vec<(PathBuf, FileChangeStamp)>,
}

fn directories_unchanged(dirs: &[(PathBuf, i128)]) -> bool {
    dirs.par_iter()
        .all(|(path, time)| directory_mtime(path) == Some(*time))
}

// Hidden rules influence membership without appearing in the indexed files.
// An in-place edit need not change the parent directory clock.
fn ignore_versions(
    root: &Path,
    dirs: &[(PathBuf, i128)],
    known_rules: Option<&[DirectoryRules]>,
) -> Option<Vec<DirectoryRules>> {
    let git = find_git_root(root).is_some();
    let mut paths = vec![root];
    if git {
        paths.extend(root.ancestors().skip(1));
    }
    if let Some(rules) = known_rules {
        // Unchanged directory clocks cover absent names. Check ancestors and
        // Git metadata separately because their clocks are outside the walk.
        paths.extend(
            rules
                .iter()
                .map(|rule| rule.directory.as_path())
                .filter(|dir| !root.starts_with(dir)),
        );
    } else {
        paths.extend(dirs.iter().skip(1).map(|(path, _)| path.as_path()));
    }
    let versions: Option<Vec<_>> = paths
        .into_par_iter()
        .map(|dir| {
            let mut files = Vec::new();
            let mut record = |path: PathBuf| {
                match path.symlink_metadata() {
                    Err(err) if err.kind() == ErrorKind::NotFound => return Some(()),
                    Ok(meta) if meta.is_file() => {}
                    _ => return None,
                }
                let (_, stamp) = FileChangeStamp::probe_regular_file(&path)?;
                if stamp == FileChangeStamp::default() {
                    return None;
                }
                files.push((path, stamp));
                Some(())
            };
            for name in STANDARD_IGNORE_FILENAMES {
                record(dir.join(name))?;
            }
            let entry = dir.join(".git");
            let has_git = git && entry.try_exists().ok()?;
            if has_git {
                let git_dirs = resolve_git_dirs_from_entry(&entry)?;
                record(git_dirs.common_dir.join("info/exclude"))?;
            }
            // An exclude file can appear inside an existing .git directory.
            Some((has_git || !files.is_empty()).then(|| DirectoryRules {
                directory: dir.to_path_buf(),
                files,
            }))
        })
        .collect();
    Some(versions?.into_iter().flatten().collect())
}

impl RepoHandle {
    /// Synchronize caller content and capture a single-use catalog for a later
    /// membership query. Capture rules before the walk reads them. Rules in
    /// previously unknown directories cause a mismatch and a normal resync.
    pub fn sync_for_catalog_reuse(
        &self,
    ) -> (
        parking_lot::RwLockReadGuard<'_, RepoState>,
        Option<SyncedCatalog>,
    ) {
        let previous = {
            let state = self.state.read();
            (!state.watcher_active && (state.initialized || self.is_ephemeral()))
                .then(|| Arc::clone(&state.walked_directories))
        };
        let rules = previous
            .as_deref()
            .and_then(|dirs| ignore_versions(self.root(), dirs, None));
        self.sync_if_needed(true);
        let state = self.state.read();
        let catalog = rules
            .filter(|_| {
                !state.watcher_active
                    && state.has_full_healthy_content()
                    && state.skipped_errors == 0
                    && state.unreachable_dirs == 0
                    && !state.walked_directories.is_empty()
            })
            .map(|rules| SyncedCatalog {
                same_directories: previous.as_deref() == Some(&*state.walked_directories),
                directories: Arc::clone(&state.walked_directories),
                rules,
            });
        (state, catalog)
    }

    /// Reuse a catalog only on its original handle and before another walk,
    /// pending write or membership change requires a normal sync.
    pub fn try_read_synced_catalog(
        &self,
        catalog: SyncedCatalog,
    ) -> Option<parking_lot::RwLockReadGuard<'_, RepoState>> {
        // Each full walk publishes a new Arc, even when the generation is equal.
        let same_walk = Arc::ptr_eq(&catalog.directories, &self.state.read().walked_directories);
        if !same_walk
            || !directories_unchanged(&catalog.directories)
            || ignore_versions(
                self.root(),
                &catalog.directories,
                catalog.same_directories.then_some(&catalog.rules),
            )? != catalog.rules
        {
            return None;
        }
        let state = self.state.read();
        (Arc::ptr_eq(&catalog.directories, &state.walked_directories)
            && !state.watcher_active
            && state.has_full_healthy_content()
            && self.sync_is_idle(true))
        .then_some(state)
    }

    /// Validate a synchronized catalog before relying on absent files. A new
    /// module can shadow an indexed one before the watcher delivers its event.
    pub fn recheck_catalog_membership(&self) {
        let dirs = {
            let state = self.state.read();
            if !state.watcher_active || !state.has_healthy_catalog() {
                return;
            }
            Arc::clone(&state.walked_directories)
        };
        // Never hold the state or dirty lock during filesystem I/O or Rayon work.
        if !directories_unchanged(&dirs) {
            self.dirty.lock().full_rescan = true;
            self.sync_if_needed(false);
        }
    }
}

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
