//! Recheck directory membership and retained file versions around catalog refreshes.

use super::super::RepoState;
use super::super::catalog::{WalkedCatalogFile, decode_indexed_file, directory_mtime};
use super::super::repo_watch::path_is_under_dir;
use super::{FileChangeStamp, FileFingerprint, IndexedDecodeKind, IndexedFile, RepoHandle};
use super::{ForcedRehash, FullSyncOptions, SearchContentScope};
use crate::git::resolve_git_dirs_from_entry;
use crate::ignore_rules::STANDARD_IGNORE_FILENAMES;
use crate::paths::find_git_root;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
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

fn open_rule(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    // An attribute-only probe can succeed while an exclusive handle keeps the
    // walker from reading the rules. Releasing that handle leaves no new stamp.
    match File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

/// Local edits normally produce events. Recheck only sharing failures and
/// linked worktree rules outside the watched tree, including absent files.
#[derive(PartialEq)]
pub(in crate::workspace) enum RuleProbe {
    Blocked { path: PathBuf, dir: PathBuf },
    Linked(PathBuf, Option<FileChangeStamp>),
    Unverifiable,
}

impl RuleProbe {
    pub(in crate::workspace) fn blocked(&self) -> bool {
        matches!(self, Self::Blocked { .. })
    }

    fn unchanged(&self) -> bool {
        match self {
            Self::Unverifiable => false,
            Self::Blocked { path, .. } => open_rule(path).is_err(),
            Self::Linked(path, stamp) => {
                *stamp != Some(FileChangeStamp::default())
                    && open_rule(path)
                        .is_ok_and(|file| file.as_ref().map(FileChangeStamp::capture) == *stamp)
            }
        }
    }
}

/// The ignore walker silently skips sharing violations. Keep shared read
/// handles until it has built this directory's matcher to close the gap
/// between probing and reading a rule.
pub(in crate::workspace) fn hold_local_rules(
    dir: &Path,
    in_git: bool,
    held: &mut Vec<File>,
    probes: &mut Vec<RuleProbe>,
) {
    let mut hold = |path: PathBuf, linked: bool| match open_rule(&path) {
        Err(_) if path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) => {}
        Err(_) => probes.push(RuleProbe::Blocked {
            path,
            dir: dir.to_owned(),
        }),
        Ok(file) => {
            // An open-reparse-point handle certifies only the link itself.
            // Do not follow it here or cache the walker's answer across calls.
            if file
                .as_ref()
                .is_some_and(|f| !f.metadata().is_ok_and(|m| m.is_file()))
            {
                probes.push(RuleProbe::Unverifiable);
                return;
            }
            if linked {
                probes.push(RuleProbe::Linked(
                    path,
                    file.as_ref().map(FileChangeStamp::capture),
                ));
            }
            held.extend(file);
        }
    };
    for name in STANDARD_IGNORE_FILENAMES {
        hold(dir.join(name), false);
    }
    if !in_git {
        return;
    }
    let git = dir.join(".git");
    match git.symlink_metadata() {
        Ok(meta) if meta.is_file() => {
            hold(git.clone(), false);
            if let Some(dirs) = resolve_git_dirs_from_entry(&git) {
                hold(dirs.git_dir.join("commondir"), true);
                hold(dirs.common_dir.join("info/exclude"), true);
            }
        }
        Ok(meta) if meta.is_dir() => hold(git.join("info/exclude"), false),
        Ok(_) => probes.push(RuleProbe::Unverifiable),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(_) => probes.push(RuleProbe::Blocked {
            path: git,
            dir: dir.to_owned(),
        }),
    }
}

fn record_rule(files: &mut Vec<(PathBuf, FileChangeStamp)>, path: PathBuf) -> Option<()> {
    let Some(file) = open_rule(&path).ok()? else {
        return Some(());
    };
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let stamp = FileChangeStamp::capture(&file);
    if stamp == FileChangeStamp::default() {
        return None;
    }
    files.push((path, stamp));
    Some(())
}

fn record_external_rule(
    root: &Path,
    files: &mut Vec<(PathBuf, FileChangeStamp)>,
    probes: &mut Vec<RuleProbe>,
    path: PathBuf,
) -> bool {
    match open_rule(&path) {
        Ok(None) => true,
        Ok(Some(file)) => {
            if !file.metadata().is_ok_and(|meta| meta.is_file()) {
                return false;
            }
            let stamp = FileChangeStamp::capture(&file);
            if stamp == FileChangeStamp::default() {
                return false;
            }
            files.push((path, stamp));
            true
        }
        Err(_) if path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) => true,
        Err(_) => {
            probes.push(RuleProbe::Blocked {
                path,
                dir: root.to_owned(),
            });
            false
        }
    }
}

/// The watcher covers the repository subtree only. Probe every candidate name
/// outside it, even if no rule file existed during the last walk.
#[derive(PartialEq)]
pub(in crate::workspace) struct ExternalRules {
    git_root: Option<PathBuf>,
    files: Vec<(PathBuf, FileChangeStamp)>,
}

impl ExternalRules {
    pub(in crate::workspace) fn recheck(repo: &RepoHandle) -> Option<Self> {
        let probes = {
            let state = repo.state.read();
            state.external_rules.as_ref()?;
            Arc::clone(&state.rule_probes)
        };
        if !probes.iter().all(RuleProbe::unchanged) {
            return None;
        }
        Self::capture(repo.root(), find_git_root(repo.root())).0
    }

    pub(in crate::workspace) fn capture(
        root: &Path,
        git_root: Option<PathBuf>,
    ) -> (Option<Self>, Vec<RuleProbe>) {
        let mut files = Vec::new();
        let mut probes = Vec::new();
        let mut verifiable = true;
        if let Some(git) = git_root.as_deref() {
            for dir in root.ancestors().skip(1) {
                // Only Git's own rules stop at the repository boundary.
                for name in STANDARD_IGNORE_FILENAMES {
                    if *name != ".gitignore" || dir.starts_with(git) {
                        verifiable &=
                            record_external_rule(root, &mut files, &mut probes, dir.join(name));
                    }
                }
            }
            // A pinned subtree or linked worktree can use an external exclude file.
            let entry = git.join(".git");
            if git != root || !entry.is_dir() {
                if let Some(git_dirs) = resolve_git_dirs_from_entry(&entry) {
                    if git_dirs.git_dir != entry {
                        verifiable &= record_external_rule(
                            root,
                            &mut files,
                            &mut probes,
                            git_dirs.git_dir.join("commondir"),
                        );
                    }
                    verifiable &= record_external_rule(
                        root,
                        &mut files,
                        &mut probes,
                        git_dirs.common_dir.join("info/exclude"),
                    );
                } else {
                    if open_rule(&entry).is_err()
                        && !entry.symlink_metadata().is_ok_and(|meta| meta.is_dir())
                    {
                        probes.push(RuleProbe::Blocked {
                            path: entry,
                            dir: root.to_owned(),
                        });
                    }
                    verifiable = false;
                }
            }
        }
        let rules = verifiable.then_some(Self { git_root, files });
        (rules, probes)
    }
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
            for name in STANDARD_IGNORE_FILENAMES {
                record_rule(&mut files, dir.join(name))?;
            }
            let entry = dir.join(".git");
            let has_git = git && entry.try_exists().ok()?;
            if has_git {
                let git_dirs = resolve_git_dirs_from_entry(&entry)?;
                record_rule(&mut files, git_dirs.common_dir.join("info/exclude"))?;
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

impl RepoState {
    /// A cold walk silently ignores locked ignore files. Preserve the
    /// catalog's coverage warning for scopes that intersect such a subtree.
    pub fn has_blocked_rules_in_scope(&self, sub_prefix: &str) -> bool {
        if self.skipped_errors == 0 {
            return false;
        }
        let scope = self.root.join(sub_prefix);
        self.rule_probes.iter().any(|probe| {
            matches!(probe, RuleProbe::Blocked { dir, .. }
                if path_is_under_dir(dir, &scope) || path_is_under_dir(&scope, dir))
        })
    }
}

impl RepoHandle {
    pub(in crate::workspace) fn full_catalog_sync_with_retries(
        &self,
        watcher_active: bool,
        load_content: bool,
        scopes: &[SearchContentScope],
        due_attempts: &HashMap<PathBuf, u8>,
        forced_rehash: &ForcedRehash,
    ) {
        let options = FullSyncOptions {
            watcher_active,
            load_content,
            scopes,
            due_attempts,
            forced_rehash,
            explicit_cache_dir: None,
        };
        if !self.full_catalog_sync_inner(options) {
            self.rescan_replaced_root(load_content, scopes);
        }
    }

    // The scan crossed a root replacement. Discard its detached snapshot and
    // rebuild once without trusting events. The next sync retries watch-before-walk.
    pub(in crate::workspace) fn rescan_replaced_root(
        &self,
        load_content: bool,
        scopes: &[SearchContentScope],
    ) {
        self.discard_replaced_watcher();
        let published = self.full_catalog_sync_inner(FullSyncOptions {
            watcher_active: false,
            load_content,
            scopes,
            due_attempts: &HashMap::new(),
            forced_rehash: &ForcedRehash {
                all: true,
                ..Default::default()
            },
            explicit_cache_dir: None,
        });
        if !published {
            self.ast_cache.invalidate_root(&self.root);
            self.state.write().discard_unstable_catalog();
        }
    }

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
                false,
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
                Some((
                    &file.rel_posix,
                    file.fingerprint,
                    current.stamp,
                    current.stamp_stable_at_read,
                ))
            } else {
                Some(stale)
            }
        })
        .collect();
    for (rel, fingerprint, stamp, stamp_stable_at_read) in updates {
        if let Some((old, _)) = previous.get_mut(rel) {
            old.fingerprint = fingerprint;
            old.stamp = stamp;
            old.stamp_stable_at_read = stamp_stable_at_read;
        }
    }
    reads.into_inner()
}
