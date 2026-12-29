//! Shared workspace ignore filenames and bounded directory matching.

use crate::paths::{default_ignored_dir, find_git_root, rel_posix_under, to_windows_io_path};
use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Custom ignore filename honored across search, outline, analyze, workspace index, and snapshot.
pub const ANTIGRAVITY_IGNORE_FILENAME: &str = ".antigravityignore";

/// All repo-local ignore filenames that affect catalog traversal and trigger hot-index rescan.
pub const STANDARD_IGNORE_FILENAMES: &[&str] =
    &[".gitignore", ".ignore", ANTIGRAVITY_IGNORE_FILENAME];

const MAX_IGNORE_FILE_BYTES: u64 = 256 * 1024;

/// Matcher for ignore rules at a workspace root.
#[derive(Debug, Default)]
pub struct RootIgnore {
    root: PathBuf,
    matcher: Option<Gitignore>,
}

fn read_rule_file(file: File) -> std::io::Result<Vec<u8>> {
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_IGNORE_FILE_BYTES {
        return Err(std::io::Error::other("Invalid or oversized ignore file"));
    }
    let mut raw = Vec::new();
    file.take(MAX_IGNORE_FILE_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_IGNORE_FILE_BYTES {
        return Err(std::io::Error::other("Ignore file exceeded its byte limit"));
    }
    Ok(raw)
}

impl RootIgnore {
    pub fn directory_overrides(root: &Path) -> Self {
        Self::from_filenames(root, [".ignore", ANTIGRAVITY_IGNORE_FILENAME])
    }

    pub fn allows_default_dir(&self, path: &Path) -> bool {
        let Some(name @ ("vendor" | "build")) = path.file_name().and_then(|name| name.to_str())
        else {
            return false;
        };
        let Some(matcher) = &self.matcher else {
            return false;
        };
        matches!(matcher.matched(path, true), ignore::Match::Whitelist(glob)
            if glob.original().trim_start_matches('!').trim_end_matches('/').rsplit('/').next() == Some(name))
    }

    /// Loads only the root `.antigravityignore`.
    pub fn from_root(root: &Path) -> Self {
        Self::from_filenames(root, [ANTIGRAVITY_IGNORE_FILENAME])
    }

    /// Loads the regular ignore files found in the root scan, in precedence order.
    pub fn from_workspace_files(root: &Path, files: &[String]) -> Self {
        let names = STANDARD_IGNORE_FILENAMES
            .iter()
            .copied()
            .filter(|name| files.iter().any(|file| file.as_str() == *name));
        Self::from_filenames(root, names)
    }

    pub(crate) fn from_filenames<'a>(
        root: &Path,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut builder = GitignoreBuilder::new(root);
        let mut added_any = false;
        for name in names {
            let file_path = root.join(name);
            let Ok(file) = File::open(to_windows_io_path(&file_path).as_ref()) else {
                continue;
            };
            let Ok(raw) = read_rule_file(file) else {
                continue;
            };
            let text = String::from_utf8_lossy(&raw);
            let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
            for line in clean.lines() {
                if builder.add_line(None, line).is_ok() {
                    added_any = true;
                }
            }
        }
        let matcher = if added_any {
            builder.build().ok()
        } else {
            None
        };
        Self {
            root: root.to_path_buf(),
            matcher,
        }
    }

    /// Read already-open rules in precedence order. A copy for execution must
    /// fail closed if even one rule cannot be read or compiled.
    pub fn from_pinned_files(
        root: &Path,
        files: impl IntoIterator<Item = File>,
    ) -> std::io::Result<Self> {
        let mut builder = GitignoreBuilder::new(root);
        let mut added = false;
        for file in files {
            let bytes = read_rule_file(file)?;
            let text = std::str::from_utf8(&bytes).map_err(std::io::Error::other)?;
            for line in text.trim_start_matches('\u{FEFF}').lines() {
                builder
                    .add_line(None, line)
                    .map_err(std::io::Error::other)?;
                added = true;
            }
        }
        let matcher = added
            .then(|| builder.build())
            .transpose()
            .map_err(std::io::Error::other)?;
        Ok(Self {
            root: root.to_owned(),
            matcher,
        })
    }

    /// Returns true if any rules were loaded.
    pub fn has_rules(&self) -> bool {
        self.matcher.is_some()
    }

    /// Matches one entry during a top-down scan. Pass its full path and already
    /// visited ancestors from workspace root to parent, excluding this directory.
    pub fn is_ignored_entry(&self, path: &Path, is_dir: bool, ancestors: &[&Self]) -> bool {
        // Each matcher already applies its files in precedence order. The nearest
        // explicit match wins, including a negation that re-enables an entry.
        std::iter::once(self)
            .chain(ancestors.iter().rev().copied())
            .find_map(|rules| {
                let matched = rules.matcher.as_ref()?.matched(path, is_dir);
                (!matched.is_none()).then(|| matched.is_ignore())
            })
            .unwrap_or(false)
    }

    /// Returns true when `path` (either root-relative or absolute under `root`) is ignored.
    pub fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        let Some(ref matcher) = self.matcher else {
            return false;
        };
        let target = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        matcher
            .matched_path_or_any_parents(&target, is_dir)
            .is_ignore()
    }
}

/// Default worker thread count for parallel repository directory walks (`2..=8`).
pub fn default_walk_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4)
}

/// Builds a standard parallel repository [`WalkBuilder`] honoring `.gitignore`, `.ignore`,
/// `.antigravityignore`, and pruning [`crate::paths::DEFAULT_IGNORE_DIRS`] directories.
pub fn build_repo_walk_builder(root: &Path, max_depth: usize, in_git_repo: bool) -> WalkBuilder {
    repo_walk_with_overrides(
        root,
        max_depth,
        in_git_repo,
        RootIgnore::directory_overrides(root).into(),
        |_| {},
    )
}

pub(crate) fn repo_walk_with_overrides(
    root: &Path,
    max_depth: usize,
    in_git_repo: bool,
    overrides: std::sync::Arc<RootIgnore>,
    before_descend: impl Fn(&Path) + Send + Sync + 'static,
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .threads(default_walk_threads())
        .max_depth(Some(max_depth))
        .follow_links(false)
        .hidden(true)
        .ignore(true)
        .add_custom_ignore_filename(ANTIGRAVITY_IGNORE_FILENAME)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(in_git_repo)
        .parents(in_git_repo)
        .require_git(in_git_repo);
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        if entry.file_type().is_some_and(|ft| ft.is_dir()) {
            let name = entry.file_name().to_string_lossy();
            if default_ignored_dir(&name) && !overrides.allows_default_dir(entry.path()) {
                return false;
            }
            before_descend(entry.path());
        }
        true
    });
    builder
}

/// Returns `true` when any path segment in a POSIX-relative path is hidden (starts with `.`).
pub fn path_has_hidden_segment(rel_posix: &str) -> bool {
    rel_posix
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
        .any(|seg| seg.starts_with('.'))
}

/// Returns `true` when any path segment matches [`crate::paths::DEFAULT_IGNORE_DIRS`].
pub fn path_has_default_ignored_segment(rel_posix: &str) -> bool {
    rel_posix
        .split('/')
        .filter(|seg| !seg.is_empty())
        .any(default_ignored_dir)
}

/// Returns `true` when `search_root` is ignored by standard ignore files in any ancestor directory
/// up to the enclosing git root (or `base_cwd` when outside a git repo).
pub fn path_ignored_by_ancestor_gitignore(search_root: &Path, base_cwd: &Path) -> bool {
    let git_root = find_git_root(search_root);
    let stop_at = git_root.as_deref().unwrap_or(base_cwd);
    if rel_posix_under(stop_at, search_root).is_none_or(|r| r.is_empty()) {
        return false;
    }
    let mut ancestor = search_root.parent();
    while let Some(dir) = ancestor {
        // Merge all standard ignore files in the same directory into one matcher so negations in
        // `.antigravityignore` / `.ignore` can override entries from `.gitignore`.
        let mut builder = GitignoreBuilder::new(dir);
        let mut added_any = false;
        for ignore_name in STANDARD_IGNORE_FILENAMES {
            let ignore_file = dir.join(ignore_name);
            if ignore_file.is_file()
                && matches!(
                    builder.add(&ignore_file),
                    None | Some(ignore::Error::Partial(_))
                )
            {
                added_any = true;
            }
        }
        if added_any
            && let Ok(gi) = builder.build()
            && gi
                .matched_path_or_any_parents(search_root, true)
                .is_ignore()
        {
            return true;
        }
        if dir == stop_at || rel_posix_under(stop_at, dir).is_none_or(|r| r.is_empty()) {
            break;
        }
        ancestor = dir.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "agyrs-core-agignore-{label}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn antigravity_ignore_matches_dirs_globs_anchors_and_negations() {
        let tmp = TempDirGuard::new("rules");
        std::fs::write(
            tmp.0.join(ANTIGRAVITY_IGNORE_FILENAME),
            "\u{FEFF}# comment\narchive/\n*.snap\n/root-only.txt\n!important.snap\n",
        )
        .expect("write .antigravityignore");

        let matcher = RootIgnore::from_root(&tmp.0);
        assert!(matcher.has_rules());
        assert!(matcher.is_ignored(Path::new("archive"), true));
        assert!(matcher.is_ignored(Path::new("archive/old.rs"), false));
        assert!(matcher.is_ignored(Path::new("tests/a.snap"), false));
        assert!(!matcher.is_ignored(Path::new("important.snap"), false));
        assert!(matcher.is_ignored(Path::new("root-only.txt"), false));
        assert!(!matcher.is_ignored(Path::new("nested/root-only.txt"), false));
        assert!(!matcher.is_ignored(Path::new("src/main.rs"), false));
    }

    #[test]
    fn nested_ignore_rules_override_parent_rules() {
        let tmp = TempDirGuard::new("nested-precedence");
        let src = tmp.0.join("src");
        std::fs::create_dir_all(&src).expect("create nested directory");
        std::fs::write(tmp.0.join(ANTIGRAVITY_IGNORE_FILENAME), "src/private.go\n")
            .expect("write parent rules");
        std::fs::write(src.join(".gitignore"), "!private.go\n").expect("write nested rules");
        let parent = RootIgnore::from_root(&tmp.0);
        let nested = RootIgnore::from_workspace_files(&src, &[".gitignore".into()]);

        assert!(parent.is_ignored_entry(&src.join("private.go"), false, &[]));
        assert!(!nested.is_ignored_entry(&src.join("private.go"), false, &[&parent]));

        std::fs::write(tmp.0.join(".gitignore"), "src/local.go\n").expect("write parent git rules");
        std::fs::write(src.join(".gitignore"), "!local.go\n").expect("write nested git rules");
        let parent = RootIgnore::from_workspace_files(&tmp.0, &[".gitignore".into()]);
        let nested = RootIgnore::from_workspace_files(&src, &[".gitignore".into()]);

        assert!(parent.is_ignored_entry(&src.join("local.go"), false, &[]));
        assert!(!nested.is_ignored_entry(&src.join("local.go"), false, &[&parent]));
    }
}
