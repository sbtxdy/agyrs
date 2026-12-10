//! Pure-file `.git/HEAD` + resolved ref + `.git/index` drift fingerprinting for `PreInvocation`.

use agyrs_core::paths::{
    canonicalize_best_effort, find_git_root, normalize_lexical, strip_windows_verbatim,
    to_posix_path,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GitDriftFingerprint {
    pub(crate) repo_root: String,
    pub(crate) head_raw: String,
    pub(crate) ref_target: Option<String>,
    pub(crate) index_len: u64,
    pub(crate) index_mtime_ns: i128,
}

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    if meta.is_file() && meta.len() <= 4096 {
        let raw = fs::read_to_string(&dot_git).ok()?;
        let rest = raw.trim().strip_prefix("gitdir:")?.trim();
        if rest.is_empty() {
            return None;
        }
        let target = Path::new(rest);
        return Some(if target.is_absolute() {
            target.to_path_buf()
        } else {
            normalize_lexical(&repo_root.join(target))
        });
    }
    None
}

fn read_bounded_small_text(path: &Path, cap: u64) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > cap {
        return None;
    }
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

pub(crate) fn compute_git_drift_fingerprint(
    ws_root: &Path,
) -> Option<(PathBuf, GitDriftFingerprint)> {
    let repo_root = find_git_root(ws_root)
        .or_else(|| ws_root.join(".git").exists().then(|| ws_root.to_path_buf()))?;
    let git_dir = resolve_git_dir(&repo_root)?;
    let head_raw = read_bounded_small_text(&git_dir.join("HEAD"), 4096)?;
    let ref_target = if let Some(ref_rel) = head_raw.strip_prefix("ref: ").map(str::trim) {
        if ref_rel.is_empty()
            || ref_rel.contains('\0')
            || Path::new(ref_rel).is_absolute()
            || ref_rel.split(['/', '\\']).any(|s| s == "..")
        {
            None
        } else {
            let direct = read_bounded_small_text(&git_dir.join(ref_rel), 512);
            direct.or_else(|| {
                let common_rel = read_bounded_small_text(&git_dir.join("commondir"), 1024)?;
                let common_dir = normalize_lexical(&git_dir.join(common_rel));
                read_bounded_small_text(&common_dir.join(ref_rel), 512)
            })
        }
    } else {
        None
    };

    let (index_len, index_mtime_ns) = match fs::metadata(git_dir.join("index")) {
        Ok(meta) => {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX));
            (meta.len(), mtime_ns)
        }
        Err(_) => (0, 0),
    };

    let canon_repo = strip_windows_verbatim(canonicalize_best_effort(&repo_root));
    Some((
        repo_root,
        GitDriftFingerprint {
            repo_root: to_posix_path(&canon_repo.to_string_lossy()),
            head_raw,
            ref_target,
            index_len,
            index_mtime_ns,
        },
    ))
}
