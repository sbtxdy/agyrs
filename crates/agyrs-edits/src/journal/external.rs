//! External hook helpers for read-only boundary checks and pre/post snapshot checkpointing.

use super::registry::with_session_for_scope;
use super::{Change, Image, JournalSource, Record, Session, now_ms, restore};
use crate::commit::fs_ops::{
    anchor_workspace_boundary, canonicalize_link_path, canonicalize_target_path,
    collect_read_only_dir_boundaries, find_matching_read_only_dir, is_git_internal_path,
    resolve_actual_disk_path,
};
use agyrs_core::paths::{resolve_checked_path, to_posix_path};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalBeforeSnapshot {
    pub path: PathBuf,
    pub existed: bool,
    pub is_dir: bool,
    pub link_target: Option<PathBuf>,
    pub blob_hash: Option<String>,
}

fn external_entry_path(resolved: &Path) -> PathBuf {
    let path = canonicalize_link_path(resolved);
    resolve_actual_disk_path(&path).unwrap_or(path)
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
    let path = external_entry_path(&resolved);
    let (image, bytes) = restore::read_entry(&path)?;
    with_session_for_scope(&canon_ws, session_id, |session| {
        if let (Image::File(hash), Some(bytes)) = (&image, bytes) {
            if bytes.len() > session.limit {
                return Err("file exceeds checkpoint session byte limit".to_string());
            }
            session
                .write_blob_if_missing(hash, &bytes)
                .map_err(|e| e.to_string())?;
        }
        session
            .protect_external_snapshot()
            .map_err(|e| e.to_string())
    })?;
    let (link_target, blob_hash) = match &image {
        Image::Link(target) => (Some(target.clone()), None),
        Image::File(hash) => (None, Some(hash.clone())),
        _ => (None, None),
    };
    Ok(ExternalBeforeSnapshot {
        path,
        existed: !matches!(image, Image::Absent),
        is_dir: matches!(image, Image::Directory),
        link_target,
        blob_hash,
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
    let (change, blob) = read_external_change(&norm_ws, target_path, &before)?;
    with_session_for_scope(&canon_ws, session_id, |session| {
        commit_external_with_session(
            &canon_ws,
            change.before_path,
            change.after_path,
            change.before,
            change.after,
            blob,
            session,
        )
    })
}

type ExternalBlob = (String, Vec<u8>);

fn read_external_change(
    norm_ws: &Path,
    target_path: &Path,
    before: &ExternalBeforeSnapshot,
) -> Result<(Change, Option<ExternalBlob>), String> {
    let resolved = resolve_checked_path(&target_path.to_string_lossy(), norm_ws)?;
    let canonical_target = external_entry_path(&resolved);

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

    let (after_image, bytes) = restore::read_entry(&canonical_target)?;
    let after_blob = match (&after_image, bytes) {
        (Image::File(hash), Some(bytes)) => Some((hash.clone(), bytes)),
        _ => None,
    };

    Ok((
        Change {
            before_path: if before.existed {
                before.path.clone()
            } else {
                canonical_target.clone()
            },
            after_path: canonical_target,
            before: before_image,
            after: after_image,
        },
        after_blob,
    ))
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
    let record = Record {
        root: canon_ws.to_path_buf(),
        changes: vec![Change {
            before_path,
            after_path,
            before: before_image,
            after: after_image,
        }],
        ..Default::default()
    };
    store_external(session, record, after_blob.into_iter().collect())
}

fn store_external(
    session: &mut Session,
    mut record: Record,
    mut new_blobs: HashMap<String, Vec<u8>>,
) -> Result<u64, String> {
    let mut total: usize = new_blobs.values().map(Vec::len).sum();
    let mut pre_existing_sizes = HashMap::new();
    for change in &record.changes {
        if let Image::File(hash) = &change.before
            && !pre_existing_sizes.contains_key(hash)
        {
            let bytes = session.verify_pre_blob(hash).map_err(|e| e.to_string())?;
            pre_existing_sizes.insert(hash.clone(), bytes.len());
            if !new_blobs.contains_key(hash) {
                total = total.saturating_add(bytes.len());
                if total > session.limit {
                    return Err("Patch exceeds checkpoint session byte limit".into());
                }
                new_blobs.insert(hash.clone(), bytes);
            }
        }
    }
    session.latest += 1;
    let id = session.latest;
    record.id = id;
    record.time_ms = now_ms();
    record.source = JournalSource::Hook;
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
