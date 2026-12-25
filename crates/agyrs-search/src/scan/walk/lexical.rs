//! Rules for a scoped Git walk whose physical parents differ from the search scope.

use super::{WalkOptions, is_plain_real_dir};
use agyrs_core::ignore_rules::{ANTIGRAVITY_IGNORE_FILENAME, path_ignored_by_ancestor_gitignore};
use agyrs_core::paths::{canonicalize_best_effort, to_windows_io_path};
use agyrs_core::workspace::collect_walk_errors;
use ignore::{DirEntry, IncrementalIgnore, WalkBuilder};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(super) struct GitRules {
    prefix: PathBuf,
    matcher: IncrementalIgnore,
    hide_hidden: bool,
    pub(super) errors: Vec<(bool, String)>,
}

impl GitRules {
    pub(super) fn for_search(
        opts: &WalkOptions<'_>,
        git_root: &Path,
        canonical: &Path,
        penetrate: bool,
        deadline: Instant,
    ) -> Option<Self> {
        let root = opts.search_root;
        if root == canonical
            || !root
                .ancestors()
                .take_while(|dir| *dir != git_root)
                .any(|dir| !is_plain_real_dir(dir))
        {
            return None;
        }
        let anchor = if penetrate {
            // Entering an ignored cwd bypasses the rule above it, but the cwd's
            // own rules still apply when the caller searches a subdirectory.
            let cwd = opts.base_cwd;
            if cwd == root
                || cwd == git_root
                || !cwd.starts_with(git_root)
                || !root.starts_with(cwd)
                || !path_ignored_by_ancestor_gitignore(cwd, cwd)
            {
                return None;
            }
            cwd
        } else {
            git_root
        };

        // WalkBuilder canonicalizes its starting directory before loading parent
        // rules. Match from the lexical anchor instead, keeping the actual walk
        // confined to the requested directory. The library handles precedence,
        // negations and worktree excludes together, including rules below the link.
        let mut prefix = disk_spelling(anchor, root.strip_prefix(anchor).ok()?, || {
            opts.budget.is_cancelled() || Instant::now() >= deadline
        })?;
        let matcher_at = |dir: &Path| {
            WalkBuilder::new(dir)
                .parents(false)
                .git_global(false)
                .hidden(false)
                .add_custom_ignore_filename(ANTIGRAVITY_IGNORE_FILENAME)
                .build_matchers()
                .pop()
        };
        let mut matcher = matcher_at(anchor)?;
        let (scope, error) = matcher.matched_with_errors(&prefix, true);
        if scope.is_ignore() {
            // Additional rules such as .git/info/exclude can hide the entry itself.
            // Explicit selection bypasses them while retaining rules inside it.
            prefix.clear();
            matcher = matcher_at(root)?;
        }
        let mut errors = Vec::new();
        if let Some(err) = error {
            collect_walk_errors(&err, root, &mut errors);
        }
        Some(Self {
            prefix,
            matcher,
            hide_hidden: !opts.include_hidden,
            errors,
        })
    }

    pub(super) fn allows(&mut self, entry: &DirEntry, is_dir: bool, root: &Path) -> bool {
        let Ok(relative) = entry.path().strip_prefix(root) else {
            return false;
        };
        let (matched, error) = self
            .matcher
            .matched_with_errors(self.prefix.join(relative), is_dir);
        if let Some(err) = error {
            collect_walk_errors(&err, root, &mut self.errors);
        }
        // Reuse the walker's cached Windows metadata. An explicit whitelist
        // takes precedence over both dot names and the hidden attribute.
        const FILE_ATTRIBUTE_HIDDEN: u32 = 2;
        if self.hide_hidden && matched.is_none() {
            return !entry.file_name().as_encoded_bytes().starts_with(b".")
                && !entry
                    .metadata()
                    .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0);
        }
        !matched.is_ignore()
    }
}

// Restore the spelling a walk from the Git root would see. Canonicalizing a
// junction itself would substitute the target's name in anchored patterns.
fn disk_spelling(anchor: &Path, relative: &Path, stopped: impl Fn() -> bool) -> Option<PathBuf> {
    let mut path = anchor.to_path_buf();
    let mut prefix = PathBuf::new();
    for name in relative.iter() {
        if stopped() {
            return None;
        }
        let child = path.join(name);
        let on_disk = if is_plain_real_dir(&child) {
            canonicalize_best_effort(&child)
                .file_name()
                .map(ToOwned::to_owned)
        } else {
            let folded = name.to_string_lossy().to_lowercase();
            let mut matched = None;
            if let Ok(entries) = std::fs::read_dir(to_windows_io_path(&path)) {
                for entry in entries {
                    if stopped() {
                        return None;
                    }
                    let Ok(entry) = entry else { continue };
                    let candidate = entry.file_name();
                    if candidate == name {
                        matched = Some(candidate);
                        break;
                    }
                    if candidate.to_string_lossy().to_lowercase() == folded {
                        matched = Some(candidate);
                    }
                }
            }
            matched
        };
        prefix.push(on_disk.as_deref().unwrap_or(name));
        path = child;
    }
    Some(prefix)
}
