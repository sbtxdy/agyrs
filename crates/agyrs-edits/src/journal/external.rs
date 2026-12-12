//! External hook helpers for read-only boundary checks and pre/post snapshot checkpointing.

use super::registry::with_session_for_scope;
use super::{Change, Image, Record, Session, digest, now_ms};
use crate::commit::fs_ops::{
    anchor_workspace_boundary, canonicalize_link_path, canonicalize_target_path,
    collect_read_only_dir_boundaries, find_matching_read_only_dir, format_capped_read_error,
    is_git_internal_path, read_file_bytes_capped,
};
use crate::lock_diagnostics::LockConflicts;
use crate::types::MAX_EDIT_FILE_BYTES;
use agyrs_core::paths::{resolve_checked_path, to_posix_path};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalBeforeSnapshot {
    pub path: PathBuf,
    pub existed: bool,
    pub is_dir: bool,
    pub link_target: Option<PathBuf>,
    pub blob_hash: Option<String>,
}

/// Rejects `.git` internal paths and configured `--read-only-dir` / `AGYRS_READ_ONLY_DIRS` targets.
pub fn check_read_only_path(
    workspace_root: &Path,
    target_path: &Path,
    extra_read_only_dirs: &[PathBuf],
) -> Result<(), String> {
    let (norm_ws, _) = anchor_workspace_boundary(workspace_root);
    let resolved = resolve_checked_path(&target_path.to_string_lossy(), &norm_ws)?;
    let canon_target = canonicalize_target_path(&resolved);
    let link_target = canonicalize_link_path(&resolved);
    if is_git_internal_path(&resolved)
        || is_git_internal_path(&canon_target)
        || is_git_internal_path(&link_target)
    {
        return Err(format!(
            "Refusing to modify Git internal metadata path (.git): {}",
            to_posix_path(&target_path.to_string_lossy())
        ));
    }
    let read_only_dirs = collect_read_only_dir_boundaries(&norm_ws, extra_read_only_dirs);
    if let Some(ro_dir) = find_matching_read_only_dir(
        &resolved,
        &canon_target,
        Some(&link_target),
        &read_only_dirs,
    ) {
        return Err(format!(
            "Refusing to modify path inside read-only directory ({}): {}",
            to_posix_path(&ro_dir.to_string_lossy()),
            to_posix_path(&target_path.to_string_lossy())
        ));
    }
    Ok(())
}

/// Captures pre-write file bytes into the scope's blob store before an external hook edit runs.
pub fn capture_external_before_blob(
    workspace_root: &Path,
    session_id: Option<&str>,
    target_path: &Path,
) -> Result<ExternalBeforeSnapshot, String> {
    let (norm_ws, canon_ws) = anchor_workspace_boundary(workspace_root);
    let resolved = resolve_checked_path(&target_path.to_string_lossy(), &norm_ws)?;
    let canonical_target = canonicalize_link_path(&resolved);
    let locks = LockConflicts::default();

    let meta = match fs::symlink_metadata(&canonical_target) {
        Ok(m) => Some(m),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            None
        }
        Err(err) => {
            return Err(format!(
                "Cannot inspect {}: {}",
                canonical_target.display(),
                locks.format(&canonical_target, &err)
            ));
        }
    };

    let Some(meta) = meta else {
        with_session_for_scope(&canon_ws, session_id, |_| Ok(()))?;
        return Ok(ExternalBeforeSnapshot {
            path: canonical_target,
            existed: false,
            is_dir: false,
            link_target: None,
            blob_hash: None,
        });
    };

    if meta.file_type().is_symlink() {
        let link = fs::read_link(&canonical_target)
            .map_err(|e| format!("{}: {}", canonical_target.display(), e))?;
        with_session_for_scope(&canon_ws, session_id, |_| Ok(()))?;
        return Ok(ExternalBeforeSnapshot {
            path: canonical_target,
            existed: true,
            is_dir: false,
            link_target: Some(link),
            blob_hash: None,
        });
    }

    if meta.is_dir() {
        with_session_for_scope(&canon_ws, session_id, |_| Ok(()))?;
        return Ok(ExternalBeforeSnapshot {
            path: canonical_target,
            existed: true,
            is_dir: true,
            link_target: None,
            blob_hash: None,
        });
    }

    if !meta.is_file() {
        return Err(format!(
            "{}: expected a regular file",
            canonical_target.display()
        ));
    }

    let (bytes, _) =
        read_file_bytes_capped(&canonical_target, MAX_EDIT_FILE_BYTES).map_err(|e| {
            format_capped_read_error(
                &canonical_target.display().to_string(),
                &canonical_target,
                "target path is a directory",
                "File",
                e,
                &locks,
            )
        })?;
    let hash = digest(&bytes).map_err(|e| e.to_string())?;
    with_session_for_scope(&canon_ws, session_id, |session| {
        if bytes.len() > session.limit {
            return Err("file exceeds checkpoint session byte limit".to_string());
        }
        session
            .write_blob_if_missing(&hash, &bytes)
            .map_err(|e| e.to_string())
    })?;

    Ok(ExternalBeforeSnapshot {
        path: canonical_target,
        existed: true,
        is_dir: false,
        link_target: None,
        blob_hash: Some(hash),
    })
}

/// Records the post-write state alongside `before` as a unified `t<id:03>.json` checkpoint transaction.
pub fn commit_external_after_snapshot(
    workspace_root: &Path,
    session_id: Option<&str>,
    target_path: &Path,
    before: ExternalBeforeSnapshot,
) -> Result<u64, String> {
    let (norm_ws, canon_ws) = anchor_workspace_boundary(workspace_root);
    let resolved = resolve_checked_path(&target_path.to_string_lossy(), &norm_ws)?;
    let canonical_target = canonicalize_link_path(&resolved);
    let locks = LockConflicts::default();

    let before_image = if !before.existed {
        Image::Absent
    } else if before.is_dir {
        Image::Directory
    } else if let Some(link) = before.link_target.clone() {
        Image::Link(link)
    } else if let Some(hash) = before.blob_hash.clone() {
        Image::File(hash)
    } else {
        return Err("Invalid ExternalBeforeSnapshot: existing file missing blob_hash".to_string());
    };

    let (after_image, after_blob): (Image, Option<(String, Vec<u8>)>) =
        match fs::symlink_metadata(&canonical_target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = fs::read_link(&canonical_target)
                    .map_err(|e| format!("{}: {}", canonical_target.display(), e))?;
                (Image::Link(link), None)
            }
            Ok(meta) if meta.is_dir() => (Image::Directory, None),
            Ok(meta) if meta.is_file() => {
                let (bytes, _) = read_file_bytes_capped(&canonical_target, MAX_EDIT_FILE_BYTES)
                    .map_err(|e| {
                        format_capped_read_error(
                            &canonical_target.display().to_string(),
                            &canonical_target,
                            "target path is a directory",
                            "File",
                            e,
                            &locks,
                        )
                    })?;
                let hash = digest(&bytes).map_err(|e| e.to_string())?;
                (Image::File(hash.clone()), Some((hash, bytes)))
            }
            Ok(_) => {
                return Err(format!(
                    "{}: expected a regular file",
                    canonical_target.display()
                ));
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                (Image::Absent, None)
            }
            Err(err) => {
                return Err(format!(
                    "Cannot inspect {}: {}",
                    canonical_target.display(),
                    locks.format(&canonical_target, &err)
                ));
            }
        };

    with_session_for_scope(&canon_ws, session_id, |session| {
        commit_external_with_session(
            &canon_ws,
            before.path,
            canonical_target,
            before_image,
            after_image,
            after_blob,
            session,
        )
    })
}

pub(super) fn commit_external_with_session(
    canon_ws: &Path,
    before_path: PathBuf,
    after_path: PathBuf,
    before_image: Image,
    after_image: Image,
    after_blob: Option<(String, Vec<u8>)>,
    session: &mut Session,
) -> Result<u64, String> {
    let mut new_blobs: HashMap<String, Vec<u8>> = HashMap::new();
    let mut pre_existing_sizes: HashMap<String, usize> = HashMap::new();
    if let Image::File(ref pre_hash) = before_image {
        let pre_bytes = session
            .verify_pre_blob(pre_hash)
            .map_err(|e| e.to_string())?;
        pre_existing_sizes.insert(pre_hash.clone(), pre_bytes.len());
        new_blobs.entry(pre_hash.clone()).or_insert(pre_bytes);
    }
    if let Some((hash, bytes)) = after_blob {
        new_blobs.insert(hash, bytes);
    }

    session.latest += 1;
    let id = session.latest;
    let record = Record {
        id,
        source: super::JournalSource::Hook,
        renames: Vec::new(),
        root: canon_ws.to_path_buf(),
        time_ms: now_ms(),
        changes: vec![Change {
            before_path,
            after_path,
            before: before_image,
            after: after_image,
        }],
        disk_bytes: 0,
    };
    let borrowed: HashMap<String, &[u8]> = new_blobs
        .iter()
        .map(|(k, v)| (k.clone(), v.as_slice()))
        .collect();
    if let Err(err) = session.store_record(record, &borrowed, &pre_existing_sizes) {
        session.expire_through(id);
        return Err(err.to_string());
    }
    Ok(id)
}
