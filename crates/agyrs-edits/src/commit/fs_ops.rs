//! Windows filesystem helpers and path safety guards.

use crate::commit::identity::entry_path_key;
use crate::lock_diagnostics::{LockConflicts, is_lock_conflict};
use crate::types::{CasMetadata, MAX_EDIT_FILE_BYTES};
use agyrs_core::encoding::{
    OpenRegularOutcome, is_likely_binary_text_buffer, open_regular_file_nonblocking,
};
use agyrs_core::paths::{
    is_windows_unc_path, normalize_lexical, rel_posix_under, resolve_checked_path, resolve_path,
    strip_windows_verbatim, strip_windows_verbatim_if_short, to_posix_path, to_windows_io_path,
    validate_existing_dir,
};
use agyrs_core::workspace::FileChangeStamp;
use agyrs_win32::win32;
use parking_lot::{Mutex, RwLock};
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Volume-scoped file identity and hardlink count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub device_id: u64,
    pub file_id: u64,
    pub n_links: u32,
}

/// Queries the Windows file ID and link count without requiring data access.
pub fn query_file_identity(path: &Path, follow_symlinks: bool) -> io::Result<Option<FileIdentity>> {
    let id = win32::file_identity_and_links(path, follow_symlinks)?;
    Ok(Some(FileIdentity {
        device_id: u64::from(id.volume_serial),
        file_id: id.file_index,
        n_links: id.n_links,
    }))
}

pub const ENV_READ_ONLY_DIRS: &str = "AGYRS_READ_ONLY_DIRS";
pub const ENV_WRITABLE_DIRS: &str = "AGYRS_WRITABLE_DIRS";
pub(crate) fn parse_outside_cwd_env_value(raw: &str) -> bool {
    if raw.trim().is_empty() {
        return false;
    }
    agyrs_core::env_flags::parse_env_bool("AGYRS_ALLOW_OUTSIDE_CWD", raw).unwrap_or(false)
}

pub fn is_outside_cwd_write_allowed() -> bool {
    std::env::var("AGYRS_ALLOW_OUTSIDE_CWD")
        .ok()
        .is_some_and(|v| parse_outside_cwd_env_value(&v))
}

static PROCESS_READ_ONLY_DIRS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

// Freeze each grant's destination at startup so replacing a symlink cannot expand the grant.
static PROCESS_WRITABLE_DIRS: RwLock<Vec<(PathBuf, PathBuf)>> = RwLock::new(Vec::new());

fn anchor_existing_writable_dir(raw: &str, base: &Path) -> Result<(PathBuf, PathBuf), String> {
    let norm = resolve_checked_path(raw, base)?;
    let canon = fs::canonicalize(to_windows_io_path(&norm).as_ref())
        .ok()
        .filter(|dir| dir.is_dir())
        .ok_or_else(|| {
            format!(
                "--writable-dir path is not an existing directory: {}",
                norm.display()
            )
        })?;
    Ok((strip_windows_verbatim(norm), strip_windows_verbatim(canon)))
}

fn anchor_writable_dirs(base: &Path, dirs: &[PathBuf]) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    dirs.iter()
        .map(|raw| anchor_existing_writable_dir(&raw.to_string_lossy(), base))
        .collect()
}

pub fn set_process_writable_dirs(base: &Path, dirs: &[PathBuf]) -> Result<(), String> {
    let roots = anchor_writable_dirs(base, dirs)?;
    *PROCESS_WRITABLE_DIRS.write() = roots;
    Ok(())
}

fn parse_writable_dirs_os(env_val: &std::ffi::OsStr, base: &Path) -> Vec<(PathBuf, PathBuf)> {
    std::env::split_paths(env_val)
        .filter_map(|raw| {
            let trimmed = raw.to_string_lossy();
            let trimmed = trimmed.trim();
            (!trimmed.is_empty())
                .then(|| anchor_existing_writable_dir(trimmed, base).ok())
                .flatten()
        })
        .collect()
}

fn collect_env_writable_dirs(base: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Some(env_val) = std::env::var_os(ENV_WRITABLE_DIRS) else {
        return Vec::new();
    };
    parse_writable_dirs_os(&env_val, base)
}

pub(crate) fn collect_writable_roots(
    base: (&Path, &Path),
    extra_dirs: &[PathBuf],
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut roots = vec![(base.0.to_owned(), base.1.to_owned())];
    roots.extend(PROCESS_WRITABLE_DIRS.read().iter().cloned());
    roots.extend(collect_env_writable_dirs(base.0));
    roots.extend(anchor_writable_dirs(base.0, extra_dirs)?);
    Ok(roots)
}

pub(crate) fn inside_writable_workspace(path: &Path, workspace: &Path) -> bool {
    let canon_path = canonicalize_target_path(path);
    let (norm_ws, canon_ws) = anchor_workspace_boundary(workspace);
    let matches =
        |root: &Path| is_path_within_dir(path, root) || is_path_within_dir(&canon_path, root);
    matches(&norm_ws)
        || matches(&canon_ws)
        || PROCESS_WRITABLE_DIRS
            .read()
            .iter()
            .any(|(norm, canon)| matches(norm) || matches(canon))
        || collect_env_writable_dirs(&norm_ws)
            .iter()
            .any(|(norm, canon)| matches(norm) || matches(canon))
}

/// Registers process-wide `--read-only-dir` boundaries enforced on every `apply_edits` call.
pub fn set_process_read_only_dirs(dirs: Vec<PathBuf>) {
    let mut guard = PROCESS_READ_ONLY_DIRS.write();
    *guard = dirs;
}

/// Collects and anchors all active read-only directory boundaries from process flags,
/// `AGYRS_READ_ONLY_DIRS`, and per-call overrides relative to `base_cwd`.
pub fn collect_read_only_dir_boundaries(
    base_cwd: &Path,
    extra_dirs: &[PathBuf],
) -> Vec<(PathBuf, PathBuf)> {
    let mut raw_dirs = PROCESS_READ_ONLY_DIRS.read().clone();
    if let Some(env_val) = std::env::var_os(ENV_READ_ONLY_DIRS) {
        for dir in std::env::split_paths(&env_val) {
            if !dir.as_os_str().is_empty() {
                raw_dirs.push(dir);
            }
        }
    }
    raw_dirs.extend(extra_dirs.iter().cloned());

    let mut anchored = Vec::with_capacity(raw_dirs.len());
    for raw in raw_dirs {
        let trimmed = raw.to_string_lossy().trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let resolved = resolve_path(&trimmed, base_cwd);
        anchored.push(anchor_workspace_boundary(&resolved));
    }
    anchored
}

/// Returns the first anchored read-only directory matched by any of the lexical, chosen, or
/// secondary (symlink/real) paths.
pub(crate) fn find_matching_read_only_dir<'a>(
    abs_path: &Path,
    chosen: &Path,
    extra_check: Option<&Path>,
    read_only_dirs: &'a [(PathBuf, PathBuf)],
) -> Option<&'a Path> {
    for (norm_ro, canon_ro) in read_only_dirs {
        let hit = is_path_within_dir(abs_path, norm_ro)
            || is_path_within_dir(chosen, canon_ro)
            || is_path_within_dir(chosen, norm_ro)
            || extra_check.is_some_and(|other| {
                is_path_within_dir(other, canon_ro) || is_path_within_dir(other, norm_ro)
            });
        if hit {
            return Some(norm_ro.as_path());
        }
    }
    None
}

const WINDOWS_SHARING_RETRY_BUDGET: Duration = Duration::from_millis(500);
const WINDOWS_SHARING_MAX_BACKOFF: Duration = Duration::from_millis(40);

#[derive(Debug)]
pub(crate) enum CappedReadError {
    IsDir,
    TooLarge { actual: u64, limit: u64 },
    Io(io::Error),
}

fn find_orphan_backup_hint(path: &Path) -> Option<String> {
    let dir = path.parent()?;
    let name = path.file_name()?.to_string_lossy();
    let prefix = crate::commit::transaction::backup_name_prefix(&name);
    let prefix_lower = prefix.to_lowercase();
    let mut matches: Vec<String> = Vec::new();
    let entries = fs::read_dir(to_windows_io_path(dir).as_ref()).ok()?;
    for entry in entries.take(256).flatten() {
        let fname = entry.file_name().to_string_lossy().into_owned();
        if fname.to_lowercase().starts_with(&prefix_lower) {
            matches.push(fname);
            if matches.len() >= 3 {
                break;
            }
        }
    }
    if matches.is_empty() {
        None
    } else {
        matches.sort();
        Some(format!(
            " (found orphaned backup file(s): {} — a previous interrupted edit may be recoverable)",
            matches.join(", ")
        ))
    }
}

pub(crate) fn format_capped_read_error(
    rel_path: &str,
    path: &Path,
    dir_detail: &str,
    size_subject: &str,
    err: CappedReadError,
    conflicts: &LockConflicts,
) -> String {
    match err {
        CappedReadError::IsDir => format!("{rel_path}: {dir_detail}"),
        CappedReadError::TooLarge { actual, limit } => {
            format!(
                "{rel_path}: {size_subject} exceeds maximum size ({actual} bytes > {limit} bytes)"
            )
        }
        CappedReadError::Io(e) => {
            let orphan_hint = if e.kind() == io::ErrorKind::NotFound {
                find_orphan_backup_hint(path).unwrap_or_default()
            } else {
                String::new()
            };
            format!("{rel_path}: {}{orphan_hint}", conflicts.format(path, &e))
        }
    }
}

pub(super) fn check_cancelled(cancel: Option<&CancellationToken>) -> io::Result<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Edit cancelled while waiting for Windows file access",
        ));
    }
    Ok(())
}

/// Bound the entire retry window, including time spent in failed system calls. Keep
/// individual sleeps short so a cancelled request can promptly release its locks.
fn retry_windows_sharing_until<T, F, S>(
    cancel: Option<&CancellationToken>,
    mut op: F,
    mut should_abort: S,
) -> io::Result<T>
where
    F: FnMut() -> io::Result<T>,
    S: FnMut(&io::Error) -> bool,
{
    let start = Instant::now();
    let mut backoff = Duration::from_millis(5);
    loop {
        check_cancelled(cancel)?;
        let err = match op() {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        if !(is_lock_conflict(&err) || err.kind() == io::ErrorKind::PermissionDenied)
            || should_abort(&err)
        {
            return Err(err);
        }
        check_cancelled(cancel)?;
        let remaining = WINDOWS_SHARING_RETRY_BUDGET.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(err);
        }
        std::thread::sleep(backoff.min(remaining));
        backoff = (backoff * 2).min(WINDOWS_SHARING_MAX_BACKOFF);
    }
}

pub(super) fn retry_windows_sharing_cancellable<T>(
    cancel: Option<&CancellationToken>,
    op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    retry_windows_sharing_until(cancel, op, |_| false)
}

/// Journal and recovery operations must finish even if the initiating request was cancelled.
pub(crate) fn retry_windows_sharing<T, F>(op: F) -> io::Result<T>
where
    F: FnMut() -> io::Result<T>,
{
    retry_windows_sharing_cancellable(None, op)
}

fn is_readonly_target_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.permissions().readonly())
}

fn should_abort_readonly_rename_err(err: &io::Error, to: &Path) -> bool {
    err.raw_os_error() == Some(5) && is_readonly_target_file(to)
}

#[cfg(test)]
pub(crate) fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    rename_with_retry_checked(from, to, true, None, |_| Ok(()))
}

pub(super) fn rename_with_retry_checked<G>(
    from: &Path,
    to: &Path,
    replace_existing: bool,
    cancel: Option<&CancellationToken>,
    check: impl Fn(bool) -> io::Result<G>,
) -> io::Result<()> {
    let from_io = to_windows_io_path(from);
    let to_io = to_windows_io_path(to);
    let mut attempted = false;
    retry_windows_sharing_until(
        cancel,
        || {
            // A sharing error from the check itself also consumes an attempt.
            let retrying = std::mem::replace(&mut attempted, true);
            #[cfg(test)]
            super::file_lock::tests::before_swap(from_io.as_ref(), retrying)?;
            let validate = || -> io::Result<G> {
                let pin = check(retrying)?;
                if retrying {
                    check_cancelled(cancel)?;
                }
                Ok(pin)
            };
            let mut pin = Some(validate()?);
            win32::rename_file_posix_checked(&from_io, &to_io, replace_existing, || {
                if replace_existing {
                    // Another editor can rename over the pinned entry during
                    // the first attempt. Check the current entry before giving
                    // up both destination handles for MoveFileExW.
                    let _current = validate()?;
                    drop(pin.take());
                }
                Ok(())
            })
        },
        |err| should_abort_readonly_rename_err(err, to_io.as_ref()),
    )
}

/// Opens `path` once, rejects directories and non-regular files,
/// enforces `max_bytes` on both metadata and stream read (via `.take(max_bytes + 1)`),
/// and returns the raw bytes plus handle metadata.
pub(crate) fn read_file_bytes_capped(
    path: &Path,
    max_bytes: u64,
) -> Result<(Vec<u8>, fs::Metadata), CappedReadError> {
    read_file_bytes_capped_with(path, max_bytes, None, |_, meta| meta)
}

pub(crate) fn read_file_for_plan(
    path: &Path,
    cancel: Option<&CancellationToken>,
) -> Result<(Vec<u8>, CasMetadata), CappedReadError> {
    read_file_bytes_capped_with(path, MAX_EDIT_FILE_BYTES, cancel, |file, meta| {
        CasMetadata::from_fs(&meta, FileChangeStamp::capture(file))
    })
}

pub(super) fn read_file_bytes_capped_once(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, CappedReadError> {
    let io_path = to_windows_io_path(path);
    let opened = open_regular_file_nonblocking(io_path.as_ref());
    read_opened_file_capped(io_path.as_ref(), opened, max_bytes, |_, _| ()).map(|(bytes, ())| bytes)
}

fn read_file_bytes_capped_with<T>(
    path: &Path,
    max_bytes: u64,
    cancel: Option<&CancellationToken>,
    snapshot: impl FnOnce(&fs::File, fs::Metadata) -> T,
) -> Result<(Vec<u8>, T), CappedReadError> {
    let io_path = to_windows_io_path(path);
    let opened = retry_windows_sharing_cancellable(cancel, || {
        open_regular_file_nonblocking(io_path.as_ref())
    });
    read_opened_file_capped(io_path.as_ref(), opened, max_bytes, snapshot)
}

fn read_opened_file_capped<T>(
    io_path: &Path,
    opened: io::Result<OpenRegularOutcome>,
    max_bytes: u64,
    snapshot: impl FnOnce(&fs::File, fs::Metadata) -> T,
) -> Result<(Vec<u8>, T), CappedReadError> {
    let (mut file, meta) = match opened {
        Ok(OpenRegularOutcome::File(f, m)) => (f, m),
        Ok(OpenRegularOutcome::NotRegularFile) => {
            if fs::metadata(io_path).is_ok_and(|m| m.is_dir()) {
                return Err(CappedReadError::IsDir);
            }
            return Err(CappedReadError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target path is not a regular file",
            )));
        }
        Err(err) => {
            if matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::IsADirectory
            ) && fs::metadata(io_path).is_ok_and(|m| m.is_dir())
            {
                return Err(CappedReadError::IsDir);
            }
            return Err(CappedReadError::Io(err));
        }
    };
    if meta.len() > max_bytes {
        return Err(CappedReadError::TooLarge {
            actual: meta.len(),
            limit: max_bytes,
        });
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(256 * 1024).saturating_add(1));
    // Capture before reading so a concurrent rewrite cannot attach a newer stamp to old bytes.
    let metadata = snapshot(&file, meta);
    file.by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(CappedReadError::Io)?;
    if buf.len() as u64 > max_bytes {
        return Err(CappedReadError::TooLarge {
            actual: buf.len() as u64,
            limit: max_bytes,
        });
    }
    Ok((buf, metadata))
}

/// Anchors `base_cwd` to a verbatim-free lexical absolute path plus its canonical path so
/// boundary checks stay fail-closed even when callers pass relative paths (e.g. `"."`) or `\\?\` paths.
pub(crate) fn anchor_workspace_boundary(base_cwd: &Path) -> (PathBuf, PathBuf) {
    let abs_base = if base_cwd.is_absolute() {
        base_cwd.to_path_buf()
    } else if let Ok(cur) = std::env::current_dir() {
        cur.join(base_cwd)
    } else {
        canonicalize_target_path(base_cwd)
    };
    let norm_base = strip_windows_verbatim(normalize_lexical(&abs_base));
    let canon_base = canonicalize_target_path(&norm_base);
    (norm_base, canon_base)
}

/// Returns true iff `target` lies at or under `root` after verbatim-stripping lexical normalization.
/// Fails closed (returns `false`) if `root` is empty.
pub(crate) fn is_path_within_dir(target: &Path, root: &Path) -> bool {
    let norm_root = strip_windows_verbatim(normalize_lexical(root));
    if norm_root.as_os_str().is_empty() {
        return false;
    }
    let norm_target = strip_windows_verbatim(normalize_lexical(target));
    rel_posix_under(&norm_root, &norm_target).is_some()
}

/// Returns true if `target` is lexically within `root`, or on Windows when `canon_ok` holds
/// and expanding genuine non-reparse-point 8.3 short-path segments (e.g. `RUNNER~1` ->
/// `runneradmin`) places `target` within `root` without following symlinks or junctions.
pub(crate) fn is_lexical_boundary_ok(target: &Path, root: &Path, canon_ok: bool) -> bool {
    if is_path_within_dir(target, root) {
        return true;
    }
    if canon_ok && (has_windows_short_segment(target) || has_windows_short_segment(root)) {
        let expanded_target = expand_windows_short_segments(target);
        let expanded_root = expand_windows_short_segments(root);
        return is_path_within_dir(&expanded_target, &expanded_root);
    }
    false
}

pub(crate) fn is_within_boundary_root(
    target: &Path,
    norm_root: &Path,
    canon_root: &Path,
    canon_ok: bool,
) -> bool {
    is_lexical_boundary_ok(target, norm_root, canon_ok)
        || is_lexical_boundary_ok(target, canon_root, canon_ok)
}

fn has_windows_short_segment(path: &Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().to_string_lossy().contains('~'))
}

fn expand_windows_short_segments(path: &Path) -> PathBuf {
    let norm = strip_windows_verbatim(normalize_lexical(path));
    if !has_windows_short_segment(&norm) {
        return norm;
    }
    let mut expanded = PathBuf::new();
    for comp in norm.components() {
        let std::path::Component::Normal(seg) = comp else {
            expanded.push(comp.as_os_str());
            continue;
        };
        if !seg.to_string_lossy().contains('~') {
            expanded.push(seg);
            continue;
        }
        let candidate = expanded.join(seg);
        if let Some(long_path) = resolve_windows_short_alias_path(&candidate) {
            expanded = long_path;
        } else {
            expanded = candidate;
        }
    }
    expanded
}

/// Returns true if any path segment targets Git internal metadata (`.git`),
/// without blocking `.gitignore`, `.github`, `.gitattributes`, `.gitmodules`, `.gitkeep`, etc.
pub(crate) fn is_git_internal_path(file_path: &Path) -> bool {
    file_path
        .to_string_lossy()
        .split(['\\', '/'])
        .any(|seg| seg.eq_ignore_ascii_case(".git"))
}

pub(crate) fn normalize_path_key(path: &Path) -> String {
    crate::commit::identity::normalize_identity_path_key(path)
}

fn format_io_path(path: &Path) -> PathBuf {
    strip_windows_verbatim_if_short(to_windows_io_path(path).into_owned())
}

fn matching_file_identity(path: &Path, candidate: &Path) -> Option<FileIdentity> {
    let id = query_file_identity(path, false).ok().flatten()?;
    let other = query_file_identity(candidate, false).ok().flatten()?;
    (id.file_id != 0 && id == other).then_some(id)
}

fn same_directory_entry(path: &Path, candidate: &Path) -> bool {
    path == candidate || matching_file_identity(path, candidate).is_some_and(|id| id.n_links == 1)
}

/// Only a recorded creation supplies the spelling. A folded name finds candidates,
/// but the two paths must also address the same directory on this volume.
#[derive(Default)]
pub(crate) struct CreatedDirSpellings<'a>(HashMap<String, &'a Path>);

impl<'a> CreatedDirSpellings<'a> {
    pub(crate) fn record(&mut self, dir: &'a mut PathBuf) {
        self.align_parent(dir);
        *dir = strip_windows_verbatim_if_short(std::mem::take(dir));
        self.0.insert(entry_path_key(dir), dir);
    }

    pub(crate) fn align_parent(&self, path: &mut PathBuf) {
        if !self.0.is_empty()
            && let Some(parent) = path.parent()
            && let Some(&created) = self.0.get(&entry_path_key(parent))
            && created != parent
            && same_directory_entry(parent, created)
            && let Some(name) = path.file_name()
        {
            *path = format_io_path(&created.join(name));
        }
    }
}

pub(crate) fn canonicalize_target_path(abs_path: &Path) -> PathBuf {
    let io_path = to_windows_io_path(abs_path);
    if let Ok(canon) = fs::canonicalize(io_path.as_ref()) {
        return strip_windows_verbatim_if_short(canon);
    }
    let mut trailing = Vec::new();
    let mut current = abs_path.to_path_buf();
    loop {
        let Some(parent) = current.parent() else {
            return format_io_path(abs_path);
        };
        if parent == current {
            return format_io_path(abs_path);
        }
        if let Some(name) = current.file_name() {
            trailing.push(name.to_os_string());
        }
        current = parent.to_path_buf();
        let current_io = to_windows_io_path(&current);
        if let Ok(real_ancestor) = fs::canonicalize(current_io.as_ref())
            && real_ancestor.is_dir()
        {
            let mut joined = strip_windows_verbatim(real_ancestor);
            for seg in trailing.into_iter().rev() {
                joined.push(seg);
            }
            return format_io_path(&joined);
        }
    }
}

/// Canonicalizes ancestor directories without following a symlink at the final leaf name.
pub(crate) fn canonicalize_link_path(abs_path: &Path) -> PathBuf {
    let Some(parent) = abs_path.parent().filter(|&p| p != abs_path) else {
        return format_io_path(abs_path);
    };
    let real_parent = strip_windows_verbatim(canonicalize_target_path(parent));
    let joined = match abs_path.file_name() {
        Some(name) => real_parent.join(name),
        None => real_parent,
    };
    format_io_path(&joined)
}

/// Per-batch cache of directory entry names keyed by parent directory, avoiding repeated
/// `fs::read_dir` scans when resolving exact on-disk filename casing on Windows.
#[derive(Default)]
pub(crate) struct DirCaseCache {
    dirs: Mutex<HashMap<PathBuf, Option<HashMap<String, OsString>>>>,
}

fn is_windows_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

fn resolve_windows_short_leaf(dir: &Path, link_path: &Path) -> Option<PathBuf> {
    let base = link_path.file_name()?.to_string_lossy();
    if !base.contains('~') {
        return None;
    }
    let link_io = to_windows_io_path(link_path);
    let meta = fs::symlink_metadata(link_io.as_ref()).ok()?;
    if is_windows_reparse_point(&meta) {
        return None;
    }
    // Never substitute GetFinalPathNameByHandle output across hardlinked entries.
    if matches!(query_file_identity(link_io.as_ref(), false), Ok(Some(id)) if id.n_links > 1) {
        return None;
    }
    let canon = strip_windows_verbatim(fs::canonicalize(link_io.as_ref()).ok()?);
    let canon_parent = canon.parent()?;
    let expected_parent = canonicalize_target_path(dir);
    if !same_directory_entry(canon_parent, &expected_parent) {
        return None;
    }
    let candidate = format_io_path(&dir.join(canon.file_name()?));
    same_directory_entry(link_path, &candidate).then_some(candidate)
}

fn split_parent_and_name_key(link_path: &Path) -> Option<(&Path, String)> {
    Some((
        link_path.parent()?,
        win32::windows_case_key(&link_path.file_name()?.to_string_lossy()),
    ))
}

fn lookup_cached_dir_entry(
    dir: &Path,
    cached: Option<&HashMap<String, OsString>>,
    name_key: &str,
) -> Option<PathBuf> {
    cached
        .and_then(|map| map.get(name_key))
        .map(|name| format_io_path(&dir.join(name)))
}

fn find_dir_entry_uncached(link_path: &Path, name_key: &str) -> Option<PathBuf> {
    let dir = link_path.parent()?;
    let requested = link_path.file_name()?;
    let entries = fs::read_dir(to_windows_io_path(dir).as_ref()).ok()?;
    let mut alias = None;
    let mut ambiguous = false;
    for entry in entries {
        let name = entry.ok()?.file_name();
        if name == requested {
            return Some(format_io_path(&dir.join(name)));
        }
        if win32::windows_case_key(&name.to_string_lossy()) == name_key {
            ambiguous |= alias.replace(name).is_some();
        }
    }
    // Hard links share an ID. Only a unique literal name in this directory
    // establishes which link a differently cased request addressed.
    if ambiguous {
        return None;
    }
    let candidate = format_io_path(&dir.join(alias?));
    matching_file_identity(link_path, &candidate).map(|_| candidate)
}

impl DirCaseCache {
    fn lookup_dir_entry(&self, dir: &Path, name_key: &str) -> Option<PathBuf> {
        {
            let guard = self.dirs.lock();
            if let Some(cached) = guard.get(dir) {
                return lookup_cached_dir_entry(dir, cached.as_ref(), name_key);
            }
        }
        let scanned = fs::read_dir(to_windows_io_path(dir).as_ref())
            .ok()
            .map(|entries| {
                let mut map = HashMap::new();
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    map.entry(win32::windows_case_key(&name.to_string_lossy()))
                        .or_insert(name);
                }
                map
            });
        let mut guard = self.dirs.lock();
        let entry_map = guard.entry(dir.to_path_buf()).or_insert(scanned);
        lookup_cached_dir_entry(dir, entry_map.as_ref(), name_key)
    }

    fn verified_dir_entry(&self, link_path: &Path, name_key: &str) -> Option<PathBuf> {
        let candidate = self.lookup_dir_entry(link_path.parent()?, name_key)?;
        if same_directory_entry(link_path, &candidate) {
            return Some(candidate);
        }
        // A case-sensitive directory can contain more than one matching key.
        find_dir_entry_uncached(link_path, name_key)
    }

    pub(crate) fn resolve_actual_disk_path(&self, link_path: &Path) -> Option<PathBuf> {
        let (dir, name_key) = split_parent_and_name_key(link_path)?;
        self.verified_dir_entry(link_path, &name_key)
            .or_else(|| resolve_windows_short_leaf(dir, link_path))
    }

    /// Resolves `link_path` to its on-disk long filename only when its leaf is a Windows 8.3
    /// short-name alias (contains `'~'` and does not match any literal directory entry).
    pub(crate) fn resolve_windows_short_alias_path(&self, link_path: &Path) -> Option<PathBuf> {
        let (dir, name_key) = split_parent_and_name_key(link_path)?;
        if !name_key.contains('~') || self.verified_dir_entry(link_path, &name_key).is_some() {
            return None;
        }
        resolve_windows_short_leaf(dir, link_path)
    }
}

/// Resolves `link_path` to its on-disk long filename only when its leaf is a Windows 8.3
/// short-name alias (contains `'~'` and does not match any literal directory entry).
pub(crate) fn resolve_windows_short_alias_path(link_path: &Path) -> Option<PathBuf> {
    let (dir, name_key) = split_parent_and_name_key(link_path)?;
    if !name_key.contains('~') || find_dir_entry_uncached(link_path, &name_key).is_some() {
        return None;
    }
    resolve_windows_short_leaf(dir, link_path)
}

/// Resolves the exact on-disk path without following leaf symlinks, returning the true
/// directory-entry casing (and long filename for 8.3 short aliases) on Windows, or `None` if absent.
pub(crate) fn resolve_actual_disk_path(link_path: &Path) -> Option<PathBuf> {
    let (dir, name_key) = split_parent_and_name_key(link_path)?;
    find_dir_entry_uncached(link_path, &name_key)
        .or_else(|| resolve_windows_short_leaf(dir, link_path))
}

pub(crate) fn create_file_symlink(original: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(original, to_windows_io_path(link).as_ref())
}

fn clear_readonly_for_windows_remove(path: &Path, meta: &fs::Metadata) -> bool {
    let mut perms = meta.permissions();
    if perms.readonly() {
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "Windows-only: clears FILE_ATTRIBUTE_READONLY before unlink"
        )]
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
        return true;
    }
    false
}

pub(crate) fn remove_file_ignore_not_found(path: &Path) -> io::Result<()> {
    let io_path = to_windows_io_path(path);
    let mut cleared_readonly = false;
    let is_dir_err = Cell::new(false);
    retry_windows_sharing_until(
        None,
        || loop {
            match fs::remove_file(io_path.as_ref()) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(err) => {
                    if err.kind() == io::ErrorKind::PermissionDenied
                        && let Ok(meta) = fs::symlink_metadata(io_path.as_ref())
                    {
                        if meta.is_dir() {
                            is_dir_err.set(true);
                            return Err(err);
                        }
                        if !cleared_readonly
                            && clear_readonly_for_windows_remove(io_path.as_ref(), &meta)
                        {
                            cleared_readonly = true;
                            continue;
                        }
                    }
                    return Err(err);
                }
            }
        },
        |_| is_dir_err.get(),
    )
}

pub(crate) fn read_overwrite_original(
    write_target_path: &Path,
    size: u64,
    rel_path: &str,
    conflicts: &LockConflicts,
    cancel: Option<&CancellationToken>,
) -> Result<(Vec<u8>, CasMetadata), String> {
    if size > MAX_EDIT_FILE_BYTES {
        return Err(format!(
            "{rel_path}: File exceeds maximum size ({size} bytes > {MAX_EDIT_FILE_BYTES} bytes)"
        ));
    }
    let (buffer, meta) = read_file_for_plan(write_target_path, cancel).map_err(|err| {
        format_capped_read_error(
            rel_path,
            write_target_path,
            "target path is a directory",
            "File",
            err,
            conflicts,
        )
    })?;
    if is_likely_binary_text_buffer(&buffer, None, Some(buffer.len())) {
        return Err(format!(
            "{rel_path}: Cannot overwrite binary file with text content"
        ));
    }
    Ok((buffer, meta))
}

pub(crate) fn has_windows_parent_dir_case_change(src_abs: &Path, dst_abs: &Path) -> bool {
    let (Some(src_dir), Some(dst_dir)) = (src_abs.parent(), dst_abs.parent()) else {
        return false;
    };
    let s = strip_windows_verbatim(src_dir.to_path_buf())
        .to_string_lossy()
        .replace('/', "\\");
    let d = strip_windows_verbatim(dst_dir.to_path_buf())
        .to_string_lossy()
        .replace('/', "\\");
    if !s.eq_ignore_ascii_case(&d) {
        return false;
    }
    fn strip_drive(p: &str) -> &str {
        let b = p.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            &p[2..]
        } else {
            p
        }
    }
    strip_drive(&s) != strip_drive(&d)
}

#[cfg(test)]
pub(crate) fn create_dir_alias(target: &Path, link: &Path) {
    let output = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("spawn mklink /J");
    assert!(
        output.status.success(),
        "mklink /J failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(test)]
pub(crate) fn remove_dir_alias(link: &Path) {
    let _ = fs::remove_dir(link);
}

pub(crate) fn resolve_and_validate_verify_cwd(
    raw_cwd: &str,
    norm_base: &Path,
    writable_roots: Option<&[(PathBuf, PathBuf)]>,
    read_only_dirs: &[(PathBuf, PathBuf)],
) -> Result<PathBuf, String> {
    let resolved = resolve_checked_path(raw_cwd, norm_base)
        .map_err(|err| err.replacen("Error: path ", "Error: 'verify_cwd' ", 1))?;
    let escape_err = |via_symlink: &str| {
        let cwd_display = to_posix_path(&norm_base.to_string_lossy());
        format!(
            "Error: 'verify_cwd' cannot escape workspace cwd ({cwd_display}) or configured writable directories{via_symlink}. Pass a directory inside 'cwd', use --writable-dir DIR / AGYRS_WRITABLE_DIRS, or set AGYRS_ALLOW_OUTSIDE_CWD=1."
        )
    };
    if let Some(roots) = writable_roots
        && is_windows_unc_path(&resolved.to_string_lossy())
        && !roots.iter().any(|(norm, canon)| {
            is_path_within_dir(&resolved, norm) || is_path_within_dir(&resolved, canon)
        })
    {
        return Err(escape_err(""));
    }
    let canon_verify = canonicalize_target_path(&resolved);
    if let Some(roots) = writable_roots {
        let mut allowed = false;
        let mut via_symlink = "";
        for (norm, canon) in roots {
            let canon_ok = is_path_within_dir(&canon_verify, canon);
            if is_within_boundary_root(&resolved, norm, canon, canon_ok) {
                if canon_ok {
                    allowed = true;
                    break;
                }
                via_symlink = " (resolved target escapes writable boundary via symlink)";
            }
        }
        if !allowed {
            return Err(escape_err(via_symlink));
        }
    }
    if let Some(ro_dir) =
        find_matching_read_only_dir(&resolved, &canon_verify, None, read_only_dirs)
    {
        let ro_display = to_posix_path(&ro_dir.to_string_lossy());
        return Err(format!(
            "Error: 'verify_cwd' cannot run inside read-only directory ({ro_display})."
        ));
    }
    validate_existing_dir(&canon_verify, "verify_cwd")?;
    Ok(canon_verify)
}

#[cfg(test)]
mod writable_env_tests {
    use super::*;

    #[test]
    fn parse_writable_dirs_os_accepts_existing_dirs_and_skips_missing_or_files() {
        let base =
            std::env::temp_dir().join(format!("agyrs-writable-env-test-{}", std::process::id()));
        let dir_a = base.join("dir-a");
        let dir_b = base.join("dir-b");
        let file_c = base.join("file-c.txt");
        let missing = base.join("missing-dir");
        fs::create_dir_all(&dir_a).expect("mkdir a");
        fs::create_dir_all(&dir_b).expect("mkdir b");
        fs::write(&file_c, "x").expect("write c");

        let joined = std::env::join_paths([&dir_a, &missing, &file_c, &dir_b]).expect("join_paths");
        let parsed = parse_writable_dirs_os(&joined, &base);
        assert_eq!(
            parsed.len(),
            2,
            "only existing directories should be parsed"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn retry_windows_sharing_until_aborts_immediately_when_predicate_true() {
        let mut abort_calls = 0usize;
        let err = retry_windows_sharing_until(
            None,
            || -> io::Result<()> {
                abort_calls += 1;
                Err(io::Error::from_raw_os_error(5))
            },
            |_| true,
        )
        .expect_err("abort predicate must stop retries on first attempt");
        assert_eq!(err.raw_os_error(), Some(5));
        assert_eq!(abort_calls, 1);

        let mut retry_calls = 0usize;
        let started = Instant::now();
        let err = retry_windows_sharing_until(
            None,
            || -> io::Result<()> {
                retry_calls += 1;
                Err(io::Error::from_raw_os_error(32))
            },
            |_| false,
        )
        .expect_err("exhausted retries must return last error");
        assert_eq!(err.raw_os_error(), Some(32));
        assert!(retry_calls > 1);
        assert!(started.elapsed() >= Duration::from_millis(500));
    }

    #[test]
    fn retry_windows_sharing_observes_cancellation_before_another_attempt() {
        let cancel = CancellationToken::new();
        let mut attempts = 0;
        let err = retry_windows_sharing_cancellable(Some(&cancel), || -> io::Result<()> {
            attempts += 1;
            cancel.cancel();
            Err(io::Error::from_raw_os_error(33))
        })
        .expect_err("cancelled lock wait");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(attempts, 1);
        let err = retry_windows_sharing_cancellable(Some(&cancel), || -> io::Result<()> {
            panic!("a pre-cancelled operation must not reach the filesystem")
        })
        .expect_err("cancelled before first attempt");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn should_abort_readonly_rename_err_only_matches_code_5_with_readonly_file() {
        let base =
            std::env::temp_dir().join(format!("agyrs-ro-rename-abort-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("mkdir");
        let src = base.join("src.txt");
        let dst_ro = base.join("dst_ro.txt");
        let dst_rw = base.join("dst_rw.txt");
        fs::write(&src, b"src").expect("write src");
        fs::write(&dst_ro, b"ro").expect("write dst_ro");
        fs::write(&dst_rw, b"rw").expect("write dst_rw");

        let mut ro_perms = fs::metadata(&dst_ro).expect("meta").permissions();
        ro_perms.set_readonly(true);
        fs::set_permissions(&dst_ro, ro_perms).expect("set readonly");

        let err_5 = io::Error::from_raw_os_error(5);
        let err_32 = io::Error::from_raw_os_error(32);
        assert!(should_abort_readonly_rename_err(&err_5, &dst_ro));
        assert!(!should_abort_readonly_rename_err(&err_32, &dst_ro));
        assert!(!should_abort_readonly_rename_err(&err_5, &dst_rw));

        // Read-only source moving onto a writable/non-existent target must NOT abort retries.
        let mut src_ro_perms = fs::metadata(&src).expect("meta src").permissions();
        src_ro_perms.set_readonly(true);
        fs::set_permissions(&src, src_ro_perms).expect("set src readonly");
        assert!(!should_abort_readonly_rename_err(&err_5, &dst_rw));

        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "Windows test cleanup: clears readonly before removing temp dir"
        )]
        {
            for p in [&dst_ro, &src] {
                let mut rw_perms = fs::metadata(p).expect("meta").permissions();
                rw_perms.set_readonly(false);
                let _ = fs::set_permissions(p, rw_perms);
            }
        }
        let _ = fs::remove_dir_all(&base);
    }
}
