//! Bounded suggestions for a misspelled path beside a requested target.

use crate::args::damerau_levenshtein;
use crate::ignore_rules::{RootIgnore, STANDARD_IGNORE_FILENAMES};
use crate::paths::{rel_posix_under, to_posix_path};
use crate::workspace::{WorkspaceEngine, cmp_dfs_posix};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_INDEX_ENTRIES: usize = 512;
const MAX_SUGGESTIONS: usize = 3;

/// Returns up to three existing, unignored siblings close to a missing path's name.
/// A warm healthy catalog supplies candidates. Otherwise only the target's parent is scanned.
fn suggest_similar_paths(
    missing: &Path,
    cwd: &Path,
    engine: Option<&WorkspaceEngine>,
) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (
        missing.parent(),
        missing.file_name().and_then(|n| n.to_str()),
    ) else {
        return Vec::new();
    };
    let Ok(parent_meta) = fs::metadata(parent) else {
        return Vec::new();
    };
    if !parent_meta.is_dir() || fs::symlink_metadata(missing).is_ok() {
        return Vec::new();
    }

    // Copy only sibling names while borrowing a healthy catalog. Ranking,
    // filesystem validation and ignore matching happen after releasing the guard.
    let siblings =
        indexed_siblings(cwd, parent, name, engine).unwrap_or_else(|| disk_siblings(parent));
    let requested: Vec<char> = name.to_lowercase().chars().collect();
    let mut candidates = Vec::new();
    for candidate in siblings {
        let Some(candidate_name) = candidate.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let chars: Vec<char> = candidate_name.to_lowercase().chars().collect();
        let limit = match requested.len().min(chars.len()) {
            0..=2 => 0,
            3..=5 => 1,
            _ => 2,
        };
        if requested.len().abs_diff(chars.len()) > limit {
            continue;
        }
        let distance = damerau_levenshtein(&requested, &chars);
        if distance <= limit {
            candidates.push((
                distance,
                missing.extension() != candidate.extension(),
                chars,
                candidate,
            ));
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    candidates.sort_unstable();

    // Load each applicable rule file at most once for all candidates. Only the
    // requested parent is enumerated, even when no catalog is available.
    let root = if parent.starts_with(cwd) { cwd } else { parent };
    let mut dirs: Vec<_> = parent
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .collect();
    dirs.reverse();
    let rules: Vec<_> = dirs
        .iter()
        .map(|dir| RootIgnore::from_filenames(dir, STANDARD_IGNORE_FILENAMES.iter().copied()))
        .collect();
    let mut ancestors = Vec::new();
    for (matcher, dir) in rules.iter().zip(dirs.iter().skip(1)) {
        if matcher.is_ignored_entry(dir, true, &ancestors) {
            return Vec::new();
        }
        ancestors.push(matcher);
    }
    let parent_ignore = rules.last().expect("the requested parent has a matcher");
    let mut suggestions = Vec::with_capacity(MAX_SUGGESTIONS);
    for (_, _, _, candidate) in candidates.into_iter().take(16) {
        let Ok(meta) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if (meta.is_file() || meta.is_dir())
            && !parent_ignore.is_ignored_entry(&candidate, meta.is_dir(), &ancestors)
        {
            suggestions.push(candidate);
            if suggestions.len() == MAX_SUGGESTIONS {
                break;
            }
        }
    }
    suggestions
}

/// Appends a short same-directory correction hint when nearby paths are a close match.
pub fn with_path_suggestion(
    message: String,
    display: &str,
    missing: &Path,
    cwd: &Path,
    engine: Option<&WorkspaceEngine>,
) -> String {
    let suggestions = suggest_similar_paths(missing, cwd, engine);
    if suggestions.is_empty() {
        return message;
    }
    let display_parent = Path::new(display).parent().unwrap_or_else(|| Path::new(""));
    let labels = suggestions
        .iter()
        .filter_map(|path| {
            let name = path.file_name()?;
            let label = display_parent.join(name);
            Some(to_posix_path(&label.to_string_lossy()))
        })
        .collect::<Vec<_>>();
    if labels.is_empty() {
        message
    } else {
        format!("{message}. Did you mean: {}?", labels.join(", "))
    }
}

fn indexed_siblings(
    cwd: &Path,
    parent: &Path,
    name: &str,
    engine: Option<&WorkspaceEngine>,
) -> Option<Vec<PathBuf>> {
    let repo = engine?.get_tracked_repo(cwd)?;
    if repo.root() != cwd {
        return None;
    }
    let parent_rel = rel_posix_under(repo.root(), parent)?;
    let prefix = if parent_rel.is_empty() {
        String::new()
    } else {
        format!("{parent_rel}/")
    };
    let root = repo.root().to_path_buf();
    let state = repo.read_state();
    if !state.has_healthy_catalog() {
        return None;
    }

    let mut candidates = Vec::new();
    let requested_rel = format!("{prefix}{name}");
    let file_center = state
        .lex_order_indices
        .partition_point(|&index| state.files[index].rel_posix.as_str() < requested_rel.as_str());
    let file_start = file_center.saturating_sub(MAX_INDEX_ENTRIES / 2);
    let file_end = file_center
        .saturating_add(MAX_INDEX_ENTRIES / 2)
        .min(state.lex_order_indices.len());
    for &index in &state.lex_order_indices[file_start..file_end] {
        let rel = state.files[index].rel_posix.as_str();
        if rel.starts_with(&prefix) && !rel[prefix.len()..].contains('/') {
            candidates.push(root.join(rel));
        }
    }

    let dir_center = state
        .dirs
        .partition_point(|dir| cmp_dfs_posix(&dir.rel_posix, &requested_rel).is_lt());
    let dir_start = dir_center.saturating_sub(MAX_INDEX_ENTRIES / 2);
    let dir_end = dir_center
        .saturating_add(MAX_INDEX_ENTRIES / 2)
        .min(state.dirs.len());
    for dir in &state.dirs[dir_start..dir_end] {
        let rel = dir.rel_posix.as_str();
        if rel.starts_with(&prefix) && !rel[prefix.len()..].contains('/') {
            candidates.push(root.join(rel));
        }
    }
    Some(candidates)
}

fn disk_siblings(parent: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .take(MAX_INDEX_ENTRIES)
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            if kind.is_symlink() {
                return None;
            }
            Some(entry.path())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "agyrs-path-hints-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create temp directory");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn suggestions_are_sibling_limited_ranked_and_respect_ignore_rules() {
        let temp = TempDir::new();
        fs::write(temp.0.join("ignore_rules.rs"), "").unwrap();
        fs::write(temp.0.join("ignored_rules.rs"), "").unwrap();
        fs::write(temp.0.join(".gitignore"), "ignored_rules.rs").unwrap();
        fs::create_dir(temp.0.join("nested")).unwrap();
        fs::write(temp.0.join("nested/ignore_rules.rs"), "").unwrap();

        let missing = temp.0.join("ignroe_rules.rs");
        let cold = suggest_similar_paths(&missing, &temp.0, None);
        assert_eq!(cold, [temp.0.join("ignore_rules.rs")]);

        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(&temp.0);
        repo.sync_if_needed(false);

        let found = suggest_similar_paths(&missing, &temp.0, Some(&engine));
        assert_eq!(found, [temp.0.join("ignore_rules.rs")]);
        let message = with_path_suggestion(
            "Path does not exist: ignroe_rules.rs".into(),
            "ignroe_rules.rs",
            &missing,
            &temp.0,
            Some(&engine),
        );
        assert!(
            message.ends_with("Did you mean: ignore_rules.rs?"),
            "{message}"
        );
    }

    #[test]
    fn suggestions_check_parent_rules_and_limit_visible_siblings() {
        let temp = TempDir::new();
        let src = temp.0.join("src");
        fs::create_dir(&src).unwrap();
        for name in ["abc.rs", "abd.rs", "abe.rs", "abf.rs", "abg.rs"] {
            fs::write(src.join(name), "").unwrap();
        }
        fs::write(temp.0.join(".gitignore"), "src/abc.rs\nsrc/abd.rs\n").unwrap();
        fs::write(src.join(".ignore"), "!abd.rs\n").unwrap();
        let missing = src.join("abz.rs");
        assert_eq!(
            suggest_similar_paths(&missing, &temp.0, None),
            [src.join("abd.rs"), src.join("abe.rs"), src.join("abf.rs")]
        );
        fs::write(temp.0.join(".gitignore"), "src/\n").unwrap();
        assert!(suggest_similar_paths(&missing, &temp.0, None).is_empty());
    }

    #[test]
    fn suggestions_are_silent_when_parent_is_missing_or_target_is_present() {
        let temp = TempDir::new();
        assert!(suggest_similar_paths(&temp.0.join("missing.rs"), &temp.0, None).is_empty());
        fs::write(temp.0.join("present.rs"), "").unwrap();
        assert!(suggest_similar_paths(&temp.0.join("present.rs"), &temp.0, None).is_empty());
        assert!(
            suggest_similar_paths(&temp.0.join("elsewhere/missing.rs"), &temp.0, None).is_empty()
        );
    }
}
