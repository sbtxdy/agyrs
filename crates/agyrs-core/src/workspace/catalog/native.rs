//! Experimental Windows enumeration with the existing hierarchical ignore matcher.
//! A failure discards partial output so the regular walker can report blind spots.

use super::{
    FileFingerprint, IndexedDir, MAX_INDEXED_FILES, MAX_WALK_DEPTH, RootIgnore, WalkedCatalog,
    WalkedCatalogFile, cmp_dfs_posix, directory_mtime, is_agy_transient_file, prunes_directory,
    repo_walk_with_overrides, to_posix_path, to_windows_io_path,
};
use agyrs_win32::win32::visit_directory;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) fn walk(
    root: &Path,
    in_git_repo: bool,
    overrides: &Arc<RootIgnore>,
) -> Option<WalkedCatalog> {
    walk_with_limit(root, in_git_repo, overrides, MAX_INDEXED_FILES)
}

fn walk_with_limit(
    root: &Path,
    in_git_repo: bool,
    overrides: &Arc<RootIgnore>,
    file_limit: usize,
) -> Option<WalkedCatalog> {
    // IncrementalIgnore's Windows hidden check would stat each file. Use the same
    // precedence with the FILE_ATTRIBUTE_HIDDEN bit from the directory record.
    let mut builder =
        repo_walk_with_overrides(root, MAX_WALK_DEPTH, in_git_repo, Arc::clone(overrides));
    let mut matcher = builder.hidden(false).build_matchers().pop()?;
    let mut pending = vec![(PathBuf::new(), None::<usize>)];
    let mut files = Vec::new();
    let mut dirs: Vec<IndexedDir> = Vec::new();
    let mut truncated = false;
    while let Some((relative, index)) = pending.pop() {
        let parent = root.join(&relative);
        let metadata = visit_directory(&to_windows_io_path(&parent), |entry| {
            let rel = relative.join(&entry.name);
            let (matched, error) = matcher.matched_with_errors(&rel, entry.is_directory);
            if error.is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let name = entry.name.to_string_lossy();
            if matched.is_ignore() || (matched.is_none() && (entry.hidden || name.starts_with('.')))
            {
                return Ok(true);
            }
            // The native record alone does not distinguish links from other kinds
            // of reparse points. Preserve the regular walker's link and error policy.
            if entry.reparse_point {
                return Err(io::ErrorKind::Unsupported.into());
            }
            let abs_path = root.join(&rel);
            let rel_posix = to_posix_path(&rel.to_string_lossy());
            if entry.is_directory {
                if prunes_directory(&abs_path, overrides) {
                    return Ok(true);
                }
                if dirs.len() >= MAX_INDEXED_FILES {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                let mtime_ns = if matched.should_descend() {
                    pending.push((rel, Some(dirs.len())));
                    0 // Filled from the directory's own handle when enumerated.
                } else {
                    directory_mtime(&abs_path).unwrap_or_default()
                };
                dirs.push(IndexedDir {
                    rel_posix,
                    abs_path,
                    mtime_ns,
                });
            } else if !is_agy_transient_file(&name) {
                if files.len() >= file_limit {
                    truncated = true;
                    return Ok(false);
                }
                let fingerprint = FileFingerprint {
                    len: entry.length,
                    mtime_ns: entry.modified_ns,
                };
                files.push(WalkedCatalogFile {
                    rel_posix,
                    abs_path,
                    fingerprint,
                });
            }
            Ok(true)
        })
        .ok()?;
        if let Some(i) = index {
            dirs[i].mtime_ns = FileFingerprint::from_metadata(&metadata).mtime_ns;
        }
        if truncated {
            // Pending siblings will not get a visit. Probe each directory
            // itself, as the parent entry can contain an older timestamp.
            for (_, index) in pending {
                let dir = &mut dirs[index?];
                dir.mtime_ns = directory_mtime(&dir.abs_path)?;
            }
            break;
        }
    }
    files.sort_unstable_by(|a, b| cmp_dfs_posix(&a.rel_posix, &b.rel_posix));
    dirs.sort_unstable_by(|a, b| cmp_dfs_posix(&a.rel_posix, &b.rel_posix));
    Some(WalkedCatalog {
        files,
        dirs,
        truncated,
        symlink_paths: Default::default(),
        unreachable_dirs: 0,
        unreachable_dir_samples: vec![],
        skipped_errors: 0,
        skipped_samples: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn truncated_scan_keeps_directory_stamps_for_unvisited_siblings() {
        let root = std::env::temp_dir().join(format!(
            "agyrs-scan-limit-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        // Whichever sibling is visited first reaches the file limit.
        for dir in ["one", "two"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            for file in ["a.rs", "b.rs"] {
                fs::write(root.join(dir).join(file), "").unwrap();
            }
        }
        let overrides = Arc::new(RootIgnore::directory_overrides(&root));
        let catalog = walk_with_limit(&root, false, &overrides, 1).expect("truncated traversal");
        assert!(catalog.truncated);
        assert_eq!(catalog.files.len(), 1);
        assert_eq!(catalog.dirs.len(), 2);
        for dir in catalog.dirs {
            assert_eq!(Some(dir.mtime_ns), directory_mtime(&dir.abs_path));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_scan_matches_ignored_hidden_negated_and_nested_catalogs() {
        let root = std::env::temp_dir().join(format!(
            "agyrs-scan-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        for dir in [
            ".git/info",
            "vendor",
            "target",
            "src/内层",
            "src/obj",
            "empty",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for (file, body) in [
            (".git/info/exclude", "private.rs\n"),
            (".gitignore", "*.tmp\n"),
            (".ignore", "!vendor/\n!.allowed\n"),
            (".antigravityignore", "secret.rs\n"),
            ("src/.gitignore", "skip.txt\n!save.tmp\n"),
            (".allowed", "kept"),
            (".hidden", "hidden"),
            ("src/内层/ok.txt", "内容"),
            ("src/skip.txt", "ignored"),
            ("src/save.tmp", "kept"),
            ("vendor/license", "kept"),
            ("target/no", "ignored"),
            ("src/obj/log", "ignored"),
            ("private.rs", "ignored"),
            ("src/secret.rs", "ignored"),
        ] {
            fs::write(root.join(file), body).unwrap();
        }
        let overrides = Arc::new(RootIgnore::directory_overrides(&root));
        let regular = super::super::walk_with_ignore(&root, true, Arc::clone(&overrides));
        let native = walk(&root, true, &overrides).expect("native directory traversal");
        let files = |c: &WalkedCatalog| {
            c.files
                .iter()
                .map(|f| (f.rel_posix.clone(), f.fingerprint))
                .collect::<Vec<_>>()
        };
        let dirs = |c: &WalkedCatalog| {
            c.dirs
                .iter()
                .map(|d| (d.rel_posix.clone(), d.mtime_ns))
                .collect::<Vec<_>>()
        };
        assert_eq!(files(&regular), files(&native));
        assert_eq!(dirs(&regular), dirs(&native));
        assert!(
            native
                .files
                .iter()
                .any(|f| f.rel_posix == "src/内层/ok.txt")
        );
        assert!(native.files.iter().any(|f| f.rel_posix == "src/save.tmp"));
        assert!(!native.truncated);
        fs::remove_dir_all(root).unwrap();
    }
}
