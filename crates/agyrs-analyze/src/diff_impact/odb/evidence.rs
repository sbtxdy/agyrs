use super::{
    MAX_AST_FILE_BYTES, is_full_hex_oid, may_have_replacements, read_small_text_file,
    resolve_git_dirs, resolve_ref_file_oid, try_fast_repo_root,
};
use agyrs_core::ignore_rules::{path_has_default_ignored_segment, path_has_hidden_segment};
use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, to_windows_io_path};
mod verify_delta;

use agyrs_core::workspace::walk_snapshot;
use gix_hash::ObjectId;
use gix_object::{Find, FindHeader, Kind, tree::EntryKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use verify_delta::Digests;

const MAX_FILES: usize = 4096;
const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_DEPTH: usize = 48;

#[derive(Serialize, Deserialize, Default)]
pub struct WorktreeEvidence {
    pub files: BTreeMap<String, String>,
    pub head: Option<String>,
    pub dirty: BTreeMap<String, String>,
    pub partial: bool,
    pub excluded_tracked: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub reasons: BTreeSet<String>,
}

impl WorktreeEvidence {
    fn incomplete(&mut self, reason: &str) {
        self.partial = true;
        self.reasons.insert(reason.into());
    }
}

struct HeadTree {
    commit: ObjectId,
    files: BTreeMap<String, ObjectId>,
    excluded: bool,
}

fn head_tree(root: &Path, expired: &dyn Fn() -> bool) -> Option<HeadTree> {
    let repo = try_fast_repo_root(root)?;
    let mut prefix = rel_posix_under(&repo, root)?;
    if !prefix.is_empty() {
        prefix.push('/');
    }
    let dirs = resolve_git_dirs(&repo)?;
    if may_have_replacements(&dirs) {
        return None;
    }
    let head = read_small_text_file(&dirs.git_dir.join("HEAD"), 8192)?;
    let oid = if is_full_hex_oid(head.trim()) {
        head.trim().to_owned()
    } else {
        let name = head.trim().strip_prefix("ref:")?.trim();
        if !name.starts_with("refs/") || name.contains([':', '\\']) {
            return None;
        }
        let packed = read_small_text_file(&dirs.common_dir.join("packed-refs"), 4 * 1024 * 1024);
        resolve_ref_file_oid(&dirs, packed.as_deref(), name, 0)?
    };
    let commit = ObjectId::from_hex(oid.as_bytes()).ok()?;
    let hash = commit.kind();
    let store = gix_odb::Store::at_opts(
        dirs.objects_dir,
        hash,
        &mut std::iter::empty(),
        gix_odb::store::init::Options::default(),
    )
    .ok()?;
    let db = Arc::new(store).to_cache_arc();
    let mut buffer = Vec::new();
    let mut budget = MAX_TOTAL_BYTES;
    let mut pending = vec![(String::new(), commit, Kind::Commit)];
    let mut files = BTreeMap::new();
    let mut excluded = false;
    let mut remaining = MAX_FILES * 2;
    while let Some((parent, id, kind)) = pending.pop() {
        if expired() || db.try_header(&id).ok()??.size > MAX_AST_FILE_BYTES as u64 {
            return None;
        }
        buffer.clear();
        let object = db.try_find(&id, &mut buffer).ok()??;
        budget = budget.checked_sub(object.data.len())?;
        if object.kind != kind || gix_object::compute_hash(hash, kind, object.data).ok()? != id {
            return None;
        }
        if kind == Kind::Commit {
            let tree = gix_object::CommitRef::from_bytes(object.data, hash)
                .ok()?
                .tree();
            pending.push((parent, tree, Kind::Tree));
            continue;
        }
        for entry in gix_object::TreeRefIter::from_bytes(object.data, hash) {
            remaining = remaining.checked_sub(1)?;
            let entry = entry.ok()?;
            let name = std::str::from_utf8(entry.filename).ok()?;
            if name.is_empty() || name.contains(['/', '\\', ':']) || matches!(name, "." | "..") {
                return None;
            }
            let path = format!("{parent}{name}");
            if !path.starts_with(&prefix) && !prefix.starts_with(&format!("{path}/")) {
                continue;
            }
            if name.eq_ignore_ascii_case(".git") || path_has_default_ignored_segment(name) {
                excluded = true;
                continue;
            }
            if path.len() > 2048 {
                return None;
            }
            match entry.mode.kind() {
                EntryKind::Tree => {
                    pending.push((format!("{path}/"), entry.oid.to_owned(), Kind::Tree))
                }
                EntryKind::Blob | EntryKind::BlobExecutable => {
                    if let Some(relative) = path.strip_prefix(&prefix) {
                        files.insert(relative.to_owned(), entry.oid.to_owned());
                    }
                }
                EntryKind::Link | EntryKind::Commit => excluded = true,
            }
        }
    }
    Some(HeadTree {
        commit,
        files,
        excluded,
    })
}

pub fn capture_worktree_evidence(root: &Path, cancelled: &dyn Fn() -> bool) -> WorktreeEvidence {
    let root = canonicalize_best_effort(root);
    let deadline = Instant::now() + Duration::from_millis(750);
    let expired = || cancelled() || Instant::now() >= deadline;
    let mut head = head_tree(&root, &expired);
    let mut result = WorktreeEvidence {
        head: head.as_ref().map(|tree| tree.commit.to_string()),
        excluded_tracked: head.as_ref().is_some_and(|tree| tree.excluded),
        ..Default::default()
    };
    let mut budget = MAX_TOTAL_BYTES;
    let mut digests = Digests::new(&root);
    let hash = head.as_ref().map(|tree| tree.commit.kind());
    let hidden = head
        .as_ref()
        .into_iter()
        .flat_map(|tree| tree.files.keys())
        .filter(|path| path_has_hidden_segment(path))
        .flat_map(|path| {
            Path::new(path)
                .ancestors()
                .map(|ancestor| root.join(ancestor))
        })
        .collect::<BTreeSet<_>>();
    let walk = walk_snapshot(&root, MAX_DEPTH, hidden);
    for item in walk {
        if expired() {
            result.incomplete(if cancelled() {
                "cancelled"
            } else {
                "750 ms deadline"
            });
            break;
        }
        if result.files.len() >= MAX_FILES || budget == 0 {
            result.incomplete(if budget == 0 {
                "32 MiB limit"
            } else {
                "4096 file limit"
            });
            break;
        }
        let Ok(entry) = item else {
            result.incomplete("directory read error");
            continue;
        };
        if entry.depth() == MAX_DEPTH || entry.error().is_some() {
            result.incomplete("directory depth limit or ignore rule error");
        }
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let limit = budget.min(MAX_AST_FILE_BYTES);
        let Some((relative, digest)) = digests.read(entry.path(), limit, hash) else {
            result.incomplete(if limit < MAX_AST_FILE_BYTES {
                "file unreadable or exceeds remaining 32 MiB budget"
            } else {
                "file unreadable or exceeds per-file limit"
            });
            continue;
        };
        budget -= digest.len;
        if let Some(tree) = &mut head {
            match tree.files.remove(&relative) {
                Some(expected) => match digest.blob {
                    Some(actual) if actual != expected => {
                        result
                            .dirty
                            .insert(relative.clone(), "modified_bytes".into());
                    }
                    Some(_) => {}
                    None => result.incomplete("Git blob hash failed"),
                },
                None => {
                    result
                        .dirty
                        .insert(relative.clone(), "untracked_or_added".into());
                }
            }
        }
        result.files.insert(relative, digest.sha256);
    }
    if let Some(tree) = head {
        for relative in tree.files.into_keys() {
            if expired() {
                result.incomplete(if cancelled() {
                    "cancelled"
                } else {
                    "750 ms deadline"
                });
                break;
            }
            let path = root.join(&relative);
            if rel_posix_under(&root, &canonicalize_best_effort(&path)).is_some()
                && fs::symlink_metadata(to_windows_io_path(&path))
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
            {
                result.dirty.insert(relative, "deleted".into());
            } else {
                result.incomplete("tracked path unresolved");
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDirGuard;
    use agyrs_core::rev::sha256_hex;
    use gix_object::Write as _;

    #[test]
    fn worktree_evidence_compares_raw_head_blobs_without_commands_or_ignored_contents() {
        let dir = TempDirGuard::new("changes-odb");
        let root = canonicalize_best_effort(dir.path());
        let objects = root.join(".git/objects");
        fs::create_dir_all(&objects).expect("object dir");
        let db = gix_odb::at(objects, gix_hash::Kind::Sha1).expect("open database");
        let blob = db.write_buf(Kind::Blob, b"seed").expect("test blob");
        let mut tree = Vec::new();
        for path in [".hidden", "clean", "deleted", "dirty"] {
            tree.extend_from_slice(format!("100644 {path}\0").as_bytes());
            tree.extend_from_slice(blob.as_slice());
        }
        let tree = db.write_buf(Kind::Tree, &tree).expect("test tree");
        let data =
            format!("tree {tree}\nauthor A <a@b> 0 +0000\ncommitter A <a@b> 0 +0000\n\nfixture");
        let head = db
            .write_buf(Kind::Commit, data.as_bytes())
            .expect("test object");
        dir.write(".git/HEAD", &head.to_string());
        dir.write(".gitignore", "ignored\n");
        dir.write("clean", "seed");
        dir.write("dirty", "uncommitted");
        dir.write("new", "not tracked");
        dir.write("ignored", "excluded");
        dir.write(".hidden", "seed");
        dir.write(".env", "private");
        let mark = capture_worktree_evidence(&root, &|| false);
        assert_eq!(mark.head, Some(head.to_string()));
        assert!(!mark.excluded_tracked);
        assert!(!mark.partial);
        assert_eq!(mark.files.len(), 4);
        assert_eq!(mark.files["clean"], sha256_hex(b"seed"));
        assert_eq!(mark.files["dirty"], sha256_hex(b"uncommitted"));
        assert_eq!(mark.files["new"], sha256_hex(b"not tracked"));
        assert!(mark.files.contains_key(".hidden"));
        assert_eq!(mark.dirty.len(), 3);
        assert_eq!(mark.dirty["dirty"], "modified_bytes");
        assert_eq!(mark.dirty["deleted"], "deleted");
        assert_eq!(mark.dirty["new"], "untracked_or_added");
        let stored = serde_json::to_string(&mark).expect("serialize");
        for plain in ["private", "uncommitted", "not tracked", "ignored", ".env"] {
            assert!(
                !stored.contains(plain),
                "unexpected stored file or contents: {plain}"
            );
        }
    }

    #[test]
    fn worktree_evidence_is_partial_on_budget_or_cancellation() {
        let dir = TempDirGuard::new("changes-budget");
        dir.write_bytes("large", &vec![b'x'; MAX_AST_FILE_BYTES + 1]);
        dir.write("small", "ok");
        let mark = capture_worktree_evidence(dir.path(), &|| false);
        assert!(mark.partial && mark.head.is_none());
        assert!(
            mark.reasons
                .iter()
                .any(|reason| reason.contains("per-file"))
        );
        assert_eq!(mark.files.len(), 1);
        let cancelled = capture_worktree_evidence(dir.path(), &|| true);
        assert!(cancelled.partial && cancelled.files.is_empty());
        assert!(cancelled.reasons.contains("cancelled"));
    }

    #[test]
    fn worktree_evidence_canonicalizes_non_canonical_root() {
        let dir = TempDirGuard::new("changes-non-canonical");
        dir.write("nested/keep.txt", "nested");
        dir.write("small", "ok");
        let aliased_root = dir.path().join("nested").join("..");
        let mark = capture_worktree_evidence(&aliased_root, &|| false);
        assert!(!mark.partial && mark.head.is_none());
        assert_eq!(mark.files.len(), 2);
        assert!(mark.files.contains_key("small"));
        assert!(mark.files.contains_key("nested/keep.txt"));
    }

    #[test]
    fn worktree_evidence_handles_windows_paths_crossing_240_utf16_chars() {
        let dir = TempDirGuard::new("changes-odb-long");
        let root = canonicalize_best_effort(dir.path());
        assert!(
            root.to_string_lossy().encode_utf16().count() < 200,
            "temp root unexpectedly long: {}",
            root.display()
        );
        let nested_rel = format!(
            "{}/{}/{}/{}",
            "segment_alpha_0123456789_0123456789",
            "segment_beta_0123456789_0123456789",
            "segment_gamma_0123456789_0123456789",
            "segment_delta_0123456789_0123456789"
        );
        let present_rel = format!("{nested_rel}/present_long_file_name_0123456789.txt");
        let deleted_rel = format!("{nested_rel}/deleted_long_file_name_0123456789.txt");
        let present_abs = root.join(&present_rel);
        let deleted_abs = root.join(&deleted_rel);
        assert!(
            present_abs.to_string_lossy().encode_utf16().count() >= 245,
            "expected >= 245 UTF-16 chars: {}",
            present_abs.display()
        );
        fs::create_dir_all(to_windows_io_path(present_abs.parent().unwrap())).unwrap();
        fs::write(to_windows_io_path(&present_abs), b"long-present").unwrap();
        fs::write(to_windows_io_path(&deleted_abs), b"long-deleted").unwrap();

        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "core.longpaths", "true"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "seed long paths"]);

        let clean = capture_worktree_evidence(dir.path(), &|| false);
        assert!(!clean.partial, "{:?}", clean.reasons);
        assert_eq!(
            clean.files.get(&present_rel).map(String::as_str),
            Some(sha256_hex(b"long-present").as_str())
        );
        assert_eq!(
            clean.files.get(&deleted_rel).map(String::as_str),
            Some(sha256_hex(b"long-deleted").as_str())
        );
        assert!(clean.dirty.is_empty(), "{:?}", clean.dirty);

        fs::remove_file(to_windows_io_path(&deleted_abs)).unwrap();
        let after_delete = capture_worktree_evidence(dir.path(), &|| false);
        assert!(!after_delete.partial, "{:?}", after_delete.reasons);
        assert_eq!(
            after_delete.dirty.get(&deleted_rel).map(String::as_str),
            Some("deleted")
        );
        assert!(after_delete.files.contains_key(&present_rel));
    }
}
