//! Workspace walks and bounded file reads for snapshots and the trigram index.

use super::FileChangeStamp;
use super::ast_cache::FileFingerprint;
use super::repo::{
    IndexedDecodeKind, IndexedDir, MAX_INDEXED_FILE_BYTES, MAX_INDEXED_FILES, RepoHandle,
    cmp_dfs_posix, is_agy_transient_file, symlink_key,
};
use super::repo_watch::prunes_directory;
use super::sync::{ExternalRules, RuleProbe, hold_local_rules};
use super::trigram::extract_unique_trigrams;
use crate::encoding::{
    BoundedBytesRead, DetectedEncoding, RequestedEncoding, TextEncodingError, decode_text_vec_core,
    read_file_bytes_bounded, read_file_bytes_bounded_observed,
};
use crate::ignore_rules::{
    RootIgnore, build_repo_walk_builder, path_has_default_ignored_segment, path_has_hidden_segment,
    repo_walk_with_overrides,
};
use crate::paths::{
    canonicalize_best_effort, find_git_root, rel_posix_under, to_posix_path, to_windows_io_path,
};
use ignore::WalkState;
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Maximum walk depth matching `agyrs-search` / `agyrs-analyze`.
pub(super) const MAX_WALK_DEPTH: usize = 32;
/// Maximum sampled blind-spot / unreadable paths recorded per catalog walk (matching `agyrs-search`).
const MAX_WALK_SKIP_SAMPLES: usize = 5;

/// Windows directory enumeration can return the parent's cached timestamp for
/// an entry. Probe the directory itself at both collection and validation time.
pub(super) fn directory_mtime(path: &Path) -> Option<i128> {
    let meta = to_windows_io_path(path).symlink_metadata().ok()?;
    (meta.is_dir() && !meta.file_type().is_symlink())
        .then(|| FileFingerprint::from_metadata(&meta).mtime_ns)
        .filter(|time| *time != 0)
}

/// Walk a snapshot, including hidden paths only when the caller supplies them and their ancestors.
pub fn walk_snapshot(
    root: &Path,
    max_depth: usize,
    tracked_hidden: BTreeSet<PathBuf>,
) -> ignore::Walk {
    let workspace = root.to_owned();
    build_repo_walk_builder(root, max_depth, find_git_root(root).is_some())
        .hidden(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            if name.eq_ignore_ascii_case(".git")
                || (entry.file_type().is_some_and(|kind| kind.is_dir())
                    && path_has_default_ignored_segment(&name))
            {
                return false;
            }
            tracked_hidden.contains(entry.path())
                || rel_posix_under(&workspace, entry.path())
                    .is_some_and(|path| !path_has_hidden_segment(&path))
        })
        .build()
}

/// Return the relative POSIX path and complete file bytes for a snapshot under a canonical root.
pub fn read_snapshot_file(root: &Path, path: &Path, limit: usize) -> Option<(String, Vec<u8>)> {
    let relative = rel_posix_under(root, path).filter(|_| path.to_str().is_some())?;
    if !canonicalize_best_effort(path).starts_with(root) {
        return None;
    }
    let BoundedBytesRead::Ok(bytes, metadata) = read_file_bytes_bounded(path, limit as u64).ok()?
    else {
        return None;
    };
    (bytes.len() as u64 == metadata.len()).then_some((relative, bytes))
}

fn read_stamped_bytes(
    path: &Path,
    limit: u64,
) -> Result<(BoundedBytesRead, FileChangeStamp), TextEncodingError> {
    let mut stamp = FileChangeStamp::default();
    let read = read_file_bytes_bounded_observed(path, limit, |file| {
        stamp = FileChangeStamp::capture(file);
    })?;
    Ok((read, stamp))
}

/// Read an auto-decoded configuration and its version from the same handle, preserving I/O errors.
/// A default stamp requires content verification before reusing a parsed config.
pub fn read_stamped_text_checked(
    path: &Path,
    limit: u64,
) -> Result<Option<(String, FileFingerprint, FileChangeStamp)>, TextEncodingError> {
    Ok(read_stamped_text_inner(path, limit, false)?.map(StampedSource::into_parts))
}

/// Read an auto-decoded configuration and its version from the same handle.
/// A default stamp requires content verification before reusing a parsed config.
pub fn read_stamped_text(
    path: &Path,
    limit: u64,
) -> Option<(String, FileFingerprint, FileChangeStamp)> {
    read_stamped_text_checked(path, limit).ok().flatten()
}

/// Read an auto-decoded source file (with GB18030 fallback, matching indexed text and
/// `read_text_file_bounded_auto_gb_with_meta`) alongside its handle-bound fingerprint and stamp.
pub fn read_stamped_text_auto_gb(
    path: &Path,
    limit: u64,
) -> Option<(String, FileFingerprint, FileChangeStamp)> {
    read_stamped_text_inner(path, limit, true)
        .ok()?
        .map(StampedSource::into_parts)
}

pub(super) struct StampedSource {
    pub(super) raw: String,
    pub(super) fingerprint: FileFingerprint,
    pub(super) stamp: FileChangeStamp,
    pub(super) plain_utf8: bool,
    bytes_read: u64,
}

impl StampedSource {
    fn into_parts(self) -> (String, FileFingerprint, FileChangeStamp) {
        (self.raw, self.fingerprint, self.stamp)
    }
}

/// Read an indexed source path for analysis, retaining its original line endings.
pub fn read_stamped_text_canonical(
    path: &Path,
    limit: u64,
) -> Option<(String, FileFingerprint, FileChangeStamp)> {
    read_stamped_source(path, limit).map(StampedSource::into_parts)
}

pub(super) fn read_stamped_source(path: &Path, limit: u64) -> Option<StampedSource> {
    use super::repo::abs_lookup_key;
    // A parent directory may have become a junction since cataloguing.
    let resolved = std::fs::canonicalize(to_windows_io_path(path)).ok()?;
    let canonical = crate::paths::strip_windows_verbatim_if_short(resolved);
    if canonical != path && abs_lookup_key(&canonical) != abs_lookup_key(path) {
        return None;
    }
    // The fingerprint is from before the read. Reject concurrent truncation
    // or growth using the on-disk byte count, before decoding changes length.
    let source = read_stamped_text_inner(path, limit, true).ok()??;
    (source.bytes_read == source.fingerprint.len).then_some(source)
}

fn read_stamped_text_inner(
    path: &Path,
    limit: u64,
    auto_gb_fallback: bool,
) -> Result<Option<StampedSource>, TextEncodingError> {
    let (BoundedBytesRead::Ok(bytes, meta), stamp) = read_stamped_bytes(path, limit)? else {
        return Ok(None);
    };
    let bytes_read = bytes.len() as u64;
    let (decoded, fallback) = match decode_text_vec_core(
        bytes,
        &path.to_string_lossy(),
        RequestedEncoding::Auto,
        auto_gb_fallback,
        false,
    ) {
        Ok(decoded) => decoded,
        Err(err @ TextEncodingError::Io { .. }) => return Err(err),
        Err(TextEncodingError::BinaryFile(_) | TextEncodingError::Encoding(_)) => return Ok(None),
    };
    Ok(Some(StampedSource {
        raw: decoded.raw_content,
        fingerprint: FileFingerprint::from_metadata(&meta),
        stamp,
        plain_utf8: !fallback && decoded.encoding == DetectedEncoding::Utf8 && !decoded.has_bom,
        bytes_read,
    }))
}

pub(super) struct LoadedFileContent {
    pub(super) fingerprint: Option<FileFingerprint>,
    pub(super) stamp: FileChangeStamp,
    pub(super) stamp_stable_at_read: bool,
    pub(super) decode_kind: IndexedDecodeKind,
    pub(super) text: Option<Arc<str>>,
    pub(super) trigrams: Option<Vec<u32>>,
}

impl LoadedFileContent {
    fn empty(decode_kind: IndexedDecodeKind) -> Self {
        Self {
            fingerprint: None,
            stamp: FileChangeStamp::default(),
            stamp_stable_at_read: false,
            decode_kind,
            text: None,
            trigrams: None,
        }
    }
}

pub(super) fn read_and_decode_for_index(
    abs_path: &Path,
    rel_posix: &str,
    size_hint: u64,
) -> LoadedFileContent {
    let mut loaded = decode_indexed_file(abs_path, rel_posix, size_hint);
    if let Some(text) = loaded.text.as_deref() {
        loaded.trigrams = extract_unique_trigrams(text.as_bytes());
    }
    loaded
}

pub(super) fn decode_indexed_file(
    abs_path: &Path,
    rel_posix: &str,
    size_hint: u64,
) -> LoadedFileContent {
    if size_hint > MAX_INDEXED_FILE_BYTES {
        return LoadedFileContent::empty(IndexedDecodeKind::TooLarge);
    }
    let read_started = std::time::SystemTime::now();
    let (raw, fingerprint, stamp) = match read_stamped_bytes(abs_path, MAX_INDEXED_FILE_BYTES) {
        Ok((BoundedBytesRead::Ok(buf, meta), stamp)) => {
            (buf, Some(FileFingerprint::from_metadata(&meta)), stamp)
        }
        Ok((BoundedBytesRead::TooLarge(_), _)) => {
            return LoadedFileContent::empty(IndexedDecodeKind::TooLarge);
        }
        Ok((BoundedBytesRead::NotRegularFile, _)) | Err(_) => {
            return LoadedFileContent::empty(IndexedDecodeKind::Unreadable);
        }
    };
    match decode_text_vec_core(raw, rel_posix, RequestedEncoding::Auto, true, false) {
        Ok((decoded, used_non_utf8_auto)) => {
            let decode_kind = match decoded.encoding {
                DetectedEncoding::Utf16Le | DetectedEncoding::Utf16Be => {
                    if decoded.has_bom {
                        IndexedDecodeKind::Utf16Bom
                    } else {
                        IndexedDecodeKind::Utf16Bomless
                    }
                }
                DetectedEncoding::Gb18030 => IndexedDecodeKind::NonUtf8Auto,
                DetectedEncoding::Utf8 if used_non_utf8_auto => IndexedDecodeKind::NonUtf8Auto,
                DetectedEncoding::Utf8 => IndexedDecodeKind::Utf8,
            };
            LoadedFileContent {
                fingerprint,
                stamp,
                stamp_stable_at_read: fingerprint
                    .is_some_and(|fp| stamp.is_stable_at(fp, read_started)),
                decode_kind,
                text: Some(Arc::from(decoded.raw_content)),
                trigrams: None,
            }
        }
        Err(TextEncodingError::BinaryFile(_)) => LoadedFileContent {
            fingerprint,
            stamp,
            ..LoadedFileContent::empty(IndexedDecodeKind::Binary)
        },
        Err(_) => LoadedFileContent::empty(IndexedDecodeKind::Unreadable),
    }
}

pub(super) struct WalkedCatalogFile {
    pub(super) rel_posix: String,
    pub(super) abs_path: PathBuf,
    pub(super) fingerprint: FileFingerprint,
}

pub(super) struct WalkedCatalog {
    pub(super) files: Vec<WalkedCatalogFile>,
    pub(super) dirs: Vec<IndexedDir>,
    pub(super) symlink_paths: BTreeSet<PathBuf>,
    pub(super) truncated: bool,
    pub(super) unreachable_dirs: usize,
    pub(super) unreachable_dir_samples: Vec<String>,
    pub(super) skipped_errors: usize,
    pub(super) skipped_samples: Vec<String>,
}

/// Only a resident catalog can outlive a transient read failure without a
/// new walk. Its watcher cannot observe the release of a sharing lock.
#[derive(Default)]
pub(super) struct CatalogRuleReads {
    // None means the rules were unreadable and this subtree must be skipped.
    pending: Mutex<HashMap<PathBuf, Option<Vec<std::fs::File>>>>,
    probes: Mutex<Vec<RuleProbe>>,
}

impl CatalogRuleReads {
    fn begin(&self, dir: &Path, in_git: bool) {
        let mut held = Vec::new();
        let mut probes = Vec::new();
        hold_local_rules(dir, in_git, &mut held, &mut probes);
        let blocked = probes.iter().any(RuleProbe::blocked);
        if !probes.is_empty() {
            self.probes.lock().extend(probes);
        }
        if blocked || !held.is_empty() {
            self.pending
                .lock()
                .insert(dir.to_owned(), (!blocked).then_some(held));
        }
    }
}

impl RepoHandle {
    pub(super) fn walk_for_sync(
        &self,
        watcher_active: bool,
        git_root: Option<PathBuf>,
    ) -> (WalkedCatalog, Option<ExternalRules>, Arc<[RuleProbe]>) {
        let in_git = git_root.is_some();
        // Sample before parsing. A concurrent change must force a fresh walk
        // even when it lands before the new catalog is published.
        let (external, external_probes) = if watcher_active {
            ExternalRules::capture(&self.root, git_root)
        } else {
            (None, Vec::new())
        };
        let reads = watcher_active.then(|| {
            let rules = Arc::new(CatalogRuleReads::default());
            rules.probes.lock().extend(external_probes);
            rules.begin(&self.root, in_git);
            rules
        });
        let overrides = Arc::new(RootIgnore::directory_overrides(&self.root));
        self.dirty.lock().directory_overrides = Arc::clone(&overrides);
        let walked = walk_workspace_catalog(
            &self.root,
            in_git,
            overrides,
            MAX_INDEXED_FILES,
            reads.as_ref().map(Arc::clone),
        );
        let rule_probes: Arc<[RuleProbe]> = reads
            .map(|reads| {
                let drained = std::mem::take(&mut *reads.probes.lock());
                let mut merged = Vec::with_capacity(drained.len());
                for probe in drained {
                    if !merged.contains(&probe) {
                        merged.push(probe);
                    }
                }
                Arc::from(merged)
            })
            .unwrap_or_default();
        (walked, external, rule_probes)
    }
}

fn unwrap_ignore_error_path(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, err } => {
            unwrap_ignore_error_path(err).or(Some(path.as_path()))
        }
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            unwrap_ignore_error_path(err)
        }
        _ => None,
    }
}

fn unwrap_ignore_io_kind(err: &ignore::Error) -> Option<std::io::ErrorKind> {
    match err {
        ignore::Error::Io(io_err) => Some(io_err.kind()),
        ignore::Error::WithPath { err, .. }
        | ignore::Error::WithDepth { err, .. }
        | ignore::Error::WithLineNumber { err, .. } => unwrap_ignore_io_kind(err),
        _ => None,
    }
}

fn classify_single_walk_error(err: &ignore::Error, search_root: &Path) -> Option<(bool, String)> {
    if matches!(err, ignore::Error::Loop { .. }) {
        return None;
    }
    let err_path = unwrap_ignore_error_path(err);
    let is_dir = err_path.is_some_and(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()));
    if is_dir && let Some(p) = err_path {
        let rel = p
            .strip_prefix(search_root)
            .ok()
            .map(|r| to_posix_path(&r.to_string_lossy()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| to_posix_path(&p.to_string_lossy()));
        let reason = match unwrap_ignore_io_kind(err) {
            Some(std::io::ErrorKind::PermissionDenied) => "EACCES".to_string(),
            Some(kind) => kind.to_string(),
            None => err.to_string(),
        };
        return Some((true, format!("{rel}/ ({reason})")));
    }
    Some((false, err.to_string()))
}

/// Appends directory blind spots and other traversal errors in walker order.
pub fn collect_walk_errors(err: &ignore::Error, search_root: &Path, out: &mut Vec<(bool, String)>) {
    match err {
        ignore::Error::Loop { .. } => {}
        ignore::Error::Partial(errs) => {
            for sub in errs {
                collect_walk_errors(sub, search_root, out);
            }
        }
        other => {
            if let Some(entry) = classify_single_walk_error(other, search_root) {
                out.push(entry);
            }
        }
    }
}

pub(super) fn walk_workspace_catalog(
    root: &Path,
    in_git_repo: bool,
    overrides: Arc<RootIgnore>,
    max_files: usize,
    rule_reads: Option<Arc<CatalogRuleReads>>,
) -> WalkedCatalog {
    let before = rule_reads.clone();
    let builder = repo_walk_with_overrides(
        root,
        MAX_WALK_DEPTH,
        in_git_repo,
        Arc::clone(&overrides),
        move |dir| {
            if let Some(rules) = &before {
                rules.begin(dir, in_git_repo);
            }
        },
    );

    type WalkErrorBatch = Vec<(bool, String)>;

    let file_batches: Arc<Mutex<Vec<Vec<WalkedCatalogFile>>>> = Arc::new(Mutex::new(Vec::new()));
    let dir_batches: Arc<Mutex<Vec<Vec<IndexedDir>>>> = Arc::new(Mutex::new(Vec::new()));
    let error_batches: Arc<Mutex<Vec<WalkErrorBatch>>> = Arc::new(Mutex::new(Vec::new()));
    let symlink_paths = Arc::new(Mutex::new(BTreeSet::new()));
    let truncated = Arc::new(AtomicBool::new(false));
    let file_count = Arc::new(AtomicU64::new(0));
    let root_owned = root.to_path_buf();

    builder.build_parallel().run(|| {
        let f_batches = Arc::clone(&file_batches);
        let d_batches = Arc::clone(&dir_batches);
        let e_batches = Arc::clone(&error_batches);
        let syms = Arc::clone(&symlink_paths);
        let overrides = Arc::clone(&overrides);
        let trunc = Arc::clone(&truncated);
        let cnt = Arc::clone(&file_count);
        let root_ref = root_owned.clone();
        let rules = rule_reads.clone();

        struct LocalFlusher {
            files: Vec<WalkedCatalogFile>,
            dirs: Vec<IndexedDir>,
            errors: WalkErrorBatch,
            f_batches: Arc<Mutex<Vec<Vec<WalkedCatalogFile>>>>,
            d_batches: Arc<Mutex<Vec<Vec<IndexedDir>>>>,
            e_batches: Arc<Mutex<Vec<WalkErrorBatch>>>,
        }
        impl Drop for LocalFlusher {
            fn drop(&mut self) {
                if !self.files.is_empty() {
                    self.f_batches.lock().push(std::mem::take(&mut self.files));
                }
                if !self.dirs.is_empty() {
                    self.d_batches.lock().push(std::mem::take(&mut self.dirs));
                }
                if !self.errors.is_empty() {
                    self.e_batches.lock().push(std::mem::take(&mut self.errors));
                }
            }
        }

        let mut flusher = LocalFlusher {
            files: Vec::new(),
            dirs: Vec::new(),
            errors: Vec::new(),
            f_batches,
            d_batches,
            e_batches,
        };

        Box::new(move |entry_res| {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(err) => {
                    collect_walk_errors(&err, &root_ref, &mut flusher.errors);
                    return WalkState::Continue;
                }
            };
            // The parallel walker has parsed the directory's rules before
            // visiting its entry. Release the handles before processing children.
            if let Some(rules) = &rules
                && entry.file_type().is_some_and(|t| t.is_dir())
                && let Some(None) = rules.pending.lock().remove(entry.path())
            {
                return WalkState::Skip;
            }
            if entry.depth() == 0 {
                return WalkState::Continue;
            }
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(&root_ref) else {
                return WalkState::Continue;
            };
            let rel_posix = to_posix_path(&rel.to_string_lossy());
            if rel_posix.is_empty() {
                return WalkState::Continue;
            }
            if entry.path_is_symlink() {
                syms.lock().insert(symlink_key(&rel_posix));
                return WalkState::Skip;
            }
            let Some(ft) = entry.file_type() else {
                return WalkState::Continue;
            };

            if ft.is_dir() {
                // Match the watcher's ASCII-folded output directories even on a fresh walk.
                if prunes_directory(path, &overrides) {
                    return WalkState::Skip;
                }
                let mtime_ns = directory_mtime(path).unwrap_or_default();
                flusher.dirs.push(IndexedDir {
                    rel_posix,
                    abs_path: path.to_path_buf(),
                    mtime_ns,
                });
                return WalkState::Continue;
            }

            if !ft.is_file() {
                return WalkState::Continue;
            }
            let name = entry.file_name().to_string_lossy();
            if is_agy_transient_file(&name) {
                return WalkState::Continue;
            }

            let cur = cnt.fetch_add(1, Ordering::Relaxed) + 1;
            if cur as usize > max_files {
                trunc.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(err) => {
                    if unwrap_ignore_io_kind(&err) != Some(std::io::ErrorKind::NotFound) {
                        let reason = match unwrap_ignore_io_kind(&err) {
                            Some(std::io::ErrorKind::PermissionDenied) => "EACCES".to_string(),
                            Some(kind) => kind.to_string(),
                            None => err.to_string(),
                        };
                        flusher
                            .errors
                            .push((false, format!("{rel_posix} ({reason})")));
                    }
                    return WalkState::Continue;
                }
            };
            flusher.files.push(WalkedCatalogFile {
                rel_posix,
                abs_path: path.to_path_buf(),
                fingerprint: FileFingerprint::from_metadata(&meta),
            });
            WalkState::Continue
        })
    });

    let mut files: Vec<WalkedCatalogFile> = file_batches.lock().drain(..).flatten().collect();
    files.sort_unstable_by(|a, b| cmp_dfs_posix(&a.rel_posix, &b.rel_posix));

    let mut dirs: Vec<IndexedDir> = dir_batches.lock().drain(..).flatten().collect();
    dirs.sort_unstable_by(|a, b| cmp_dfs_posix(&a.rel_posix, &b.rel_posix));

    let mut raw_errors: Vec<(bool, String)> = error_batches.lock().drain(..).flatten().collect();
    if let Some(rules) = rule_reads {
        for probe in rules.probes.lock().iter() {
            let RuleProbe::Blocked { path, .. } = probe else {
                continue;
            };
            let label = rel_posix_under(root, path)
                .filter(|rel| !rel.is_empty())
                .unwrap_or_else(|| {
                    let name = path.file_name().map(|n| n.to_string_lossy());
                    let parent = path
                        .parent()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy());
                    if name.as_deref().is_some_and(|n| {
                        n.eq_ignore_ascii_case("exclude") || n.eq_ignore_ascii_case("commondir")
                    }) {
                        format!("linked worktree {}", name.unwrap_or_default())
                    } else if let Some(name) = name {
                        match parent {
                            Some(parent) => format!("external {parent}/{name}"),
                            None => format!("external {name}"),
                        }
                    } else {
                        "external ignore rules".to_string()
                    }
                });
            raw_errors.push((false, format!("{label} (unreadable ignore rules)")));
        }
    }
    raw_errors.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen_errors: HashSet<String> = HashSet::with_capacity(raw_errors.len());
    let mut unreachable_dirs = 0usize;
    let mut unreachable_dir_samples: Vec<String> = Vec::new();
    let mut skipped_errors = 0usize;
    let mut skipped_samples: Vec<String> = Vec::new();
    for (is_unreachable_dir, label) in raw_errors {
        if seen_errors.insert(label.clone()) {
            if is_unreachable_dir {
                unreachable_dirs += 1;
                if unreachable_dir_samples.len() < MAX_WALK_SKIP_SAMPLES {
                    unreachable_dir_samples.push(label);
                }
            } else {
                skipped_errors += 1;
                if skipped_samples.len() < MAX_WALK_SKIP_SAMPLES {
                    skipped_samples.push(label);
                }
            }
        }
    }

    WalkedCatalog {
        files,
        dirs,
        symlink_paths: std::mem::take(&mut *symlink_paths.lock()),
        truncated: truncated.load(Ordering::Relaxed),
        unreachable_dirs,
        unreachable_dir_samples,
        skipped_errors,
        skipped_samples,
    }
}
