//! Process-local path identity deduplication and hardlink refusal guards.

use crate::commit::fs_ops::query_file_identity;
use std::path::{Component, Path};

/// Process-local identity of a target filesystem entry within an `apply_edits` batch.
///
/// Existing single-link files are keyed by their volume-scoped file ID so case aliases,
/// Windows 8.3 short names, trailing dot/space aliases, and bind/junction aliases all merge
/// deterministically. Non-existent paths and multi-link hardlinks fall back to canonical
/// directory + normalized leaf keys so distinct hardlink directory entries (e.g. `delete a`
/// and `delete b`) remain independently addressable while modifications still refuse `n_links > 1`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum PathIdentity {
    File { device_id: u64, file_id: u64 },
    Canonical(String),
}

/// Normalizes a path into a platform-aware canonical comparison key.
///
/// On Windows, normal path components are lowercased and stripped of trailing ASCII spaces
/// and dots (matching Win32 filename normalization rules so `foo.txt.` and `FOO.TXT` collide).
pub(crate) fn normalize_identity_path_key(path: &Path) -> String {
    normalized_key(path, str::to_lowercase)
}

/// Temporary index of directory entries. Keep the shared lock and persisted
/// lookup keys stable while distinguishing names such as K and the Kelvin sign.
pub(crate) fn entry_path_key(path: &Path) -> String {
    normalized_key(path, agyrs_win32::win32::windows_case_key)
}

fn normalized_key(path: &Path, fold: fn(&str) -> String) -> String {
    let stripped = agyrs_core::paths::strip_windows_verbatim(path.to_path_buf());
    let mut out = String::new();
    let mut need_sep = false;
    for comp in stripped.components() {
        match comp {
            Component::Prefix(prefix) => {
                out.push_str(&fold(&prefix.as_os_str().to_string_lossy()));
                need_sep = false;
            }
            Component::RootDir => {
                out.push('\\');
                need_sep = false;
            }
            Component::CurDir => {
                if need_sep {
                    out.push('\\');
                }
                out.push('.');
                need_sep = true;
            }
            Component::ParentDir => {
                if need_sep {
                    out.push('\\');
                }
                out.push_str("..");
                need_sep = true;
            }
            Component::Normal(seg) => {
                if need_sep {
                    out.push('\\');
                }
                let folded = fold(&seg.to_string_lossy());
                let trimmed = folded.trim_end_matches([' ', '.']);
                if trimmed.is_empty() {
                    out.push_str(&folded);
                } else {
                    out.push_str(trimmed);
                }
                need_sep = true;
            }
        }
    }
    out
}

/// Resolves the batch deduplication identity for `path`.
pub(crate) fn resolve_path_identity(path: &Path, follow_symlinks: bool) -> PathIdentity {
    if let Ok(Some(id)) = query_file_identity(path, follow_symlinks)
        && id.n_links == 1
    {
        return PathIdentity::File {
            device_id: id.device_id,
            file_id: id.file_id,
        };
    }
    PathIdentity::Canonical(normalize_identity_path_key(path))
}

/// Refuses destructive atomic replacement on regular files that have `n_links > 1` hard links,
/// preventing temp-file atomic rename from silently breaking hard links.
pub(crate) fn reject_if_hardlinked(
    path: &Path,
    follow_symlinks: bool,
    rel_path: &str,
    action: &str,
) -> Result<(), String> {
    match query_file_identity(path, follow_symlinks) {
        Ok(Some(id)) if id.n_links > 1 => Err(format!(
            "{rel_path}: refusing to {action} hardlinked file ({} links); {}",
            id.n_links,
            if action == "delete" {
                "checkpoint rollback records file contents but cannot recreate this directory entry with its original file identity — unlink extra names before deleting"
            } else {
                "atomic replacement would break hard links — unlink extra links before editing"
            }
        )),
        _ => Ok(()),
    }
}
