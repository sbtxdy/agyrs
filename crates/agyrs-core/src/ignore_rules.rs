//! Shared workspace ignore filenames and bounded root-level matching.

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

/// Compatibility name for the custom ignore-file matcher.
pub type AntigravityIgnore = RootIgnore;

impl RootIgnore {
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

    fn from_filenames<'a>(root: &Path, names: impl IntoIterator<Item = &'a str>) -> Self {
        let mut builder = GitignoreBuilder::new(root);
        let mut added_any = false;
        for name in names {
            let Ok(file) = File::open(root.join(name)) else {
                continue;
            };
            if !file
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_IGNORE_FILE_BYTES)
            {
                continue;
            }
            let mut raw = Vec::new();
            if file
                .take(MAX_IGNORE_FILE_BYTES + 1)
                .read_to_end(&mut raw)
                .is_err()
                || raw.len() as u64 > MAX_IGNORE_FILE_BYTES
            {
                continue;
            }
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

    /// Returns true if any rules were loaded.
    pub fn has_rules(&self) -> bool {
        self.matcher.is_some()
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

        let matcher = AntigravityIgnore::from_root(&tmp.0);
        assert!(matcher.has_rules());
        assert!(matcher.is_ignored(Path::new("archive"), true));
        assert!(matcher.is_ignored(Path::new("archive/old.rs"), false));
        assert!(matcher.is_ignored(Path::new("tests/a.snap"), false));
        assert!(!matcher.is_ignored(Path::new("important.snap"), false));
        assert!(matcher.is_ignored(Path::new("root-only.txt"), false));
        assert!(!matcher.is_ignored(Path::new("nested/root-only.txt"), false));
        assert!(!matcher.is_ignored(Path::new("src/main.rs"), false));
    }
}
