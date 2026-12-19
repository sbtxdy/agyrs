//! Bounded suggestions for a misspelled path beside a requested target.

use crate::args::damerau_levenshtein;
use crate::ignore_rules::{RootIgnore, STANDARD_IGNORE_FILENAMES};
use crate::paths::{
    canonicalize_best_effort, is_same_dir, rel_posix_under, strip_windows_verbatim, to_posix_path,
    to_windows_io_path,
};
use crate::workspace::{WorkspaceEngine, cmp_dfs_posix};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_INDEX_ENTRIES: usize = 512;
const MAX_SUGGESTIONS: usize = 3;

fn find_git_root_io(dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        let dot_git = d.join(".git");
        if to_windows_io_path(&dot_git).exists() {
            return Some(d.to_path_buf());
        }
        cur = d.parent();
    }
    None
}

/// Builds a strictly prefix-consistent directory chain from the applicable ignore
/// root (`cwd` when inside the workspace, or the enclosing git root when outside)
/// down to `parent`, stripping verbatim prefixes and unifying Windows case.
fn ancestor_dir_chain(parent: &Path, cwd: &Path) -> Vec<PathBuf> {
    let norm_parent = strip_windows_verbatim(canonicalize_best_effort(parent));
    let norm_cwd = strip_windows_verbatim(canonicalize_best_effort(cwd));
    let (stop_root, rel) = if let Some(rel) = rel_posix_under(&norm_cwd, &norm_parent) {
        (norm_cwd, rel)
    } else if let Some(git_root) = find_git_root_io(&norm_parent)
        && let Some(rel) = rel_posix_under(&git_root, &norm_parent)
    {
        (git_root, rel)
    } else {
        return vec![norm_parent];
    };

    let mut dirs = Vec::new();
    let mut cur = stop_root;
    dirs.push(cur.clone());
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        cur = cur.join(seg);
        dirs.push(cur.clone());
    }
    dirs
}

/// Returns up to three existing, unignored siblings close to a missing path's name.
/// A warm healthy catalog supplies candidates when the parent subtree is bounded;
/// otherwise only the target's parent is scanned directly.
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
    let Ok(parent_meta) = fs::metadata(to_windows_io_path(parent).as_ref()) else {
        return Vec::new();
    };
    if !parent_meta.is_dir() || fs::symlink_metadata(to_windows_io_path(missing).as_ref()).is_ok() {
        return Vec::new();
    }

    // Copy only sibling names while borrowing a healthy catalog. Ranking,
    // filesystem validation and ignore matching happen after releasing the guard.
    let siblings = indexed_siblings(cwd, parent, engine).unwrap_or_else(|| disk_siblings(parent));
    let requested: Vec<char> = name.to_lowercase().chars().collect();
    let missing_ext = missing.extension().map(|e| e.to_ascii_lowercase());
    let mut candidates = Vec::new();
    for candidate_name in siblings {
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
            let candidate_ext = Path::new(&candidate_name)
                .extension()
                .map(|e| e.to_ascii_lowercase());
            candidates.push((
                distance,
                missing_ext != candidate_ext,
                chars,
                candidate_name,
            ));
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    candidates.sort_unstable();

    // Load each applicable rule file at most once for all candidates using one
    // prefix-consistent directory chain so Gitignore::matched never misses on
    // Windows case or \\?\ verbatim differences.
    let dirs = ancestor_dir_chain(parent, cwd);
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
    let norm_parent = dirs.last().expect("the requested parent has a directory");
    let parent_ignore = rules.last().expect("the requested parent has a matcher");
    let mut suggestions = Vec::with_capacity(MAX_SUGGESTIONS);
    for (_, _, _, candidate_name) in candidates.into_iter().take(16) {
        let norm_candidate = norm_parent.join(&candidate_name);
        let Ok(meta) = fs::symlink_metadata(to_windows_io_path(&norm_candidate).as_ref()) else {
            continue;
        };
        if (meta.is_file() || meta.is_dir())
            && !parent_ignore.is_ignored_entry(&norm_candidate, meta.is_dir(), &ancestors)
        {
            suggestions.push(parent.join(&candidate_name));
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
    engine: Option<&WorkspaceEngine>,
) -> Option<Vec<String>> {
    let repo = engine?.get_tracked_repo(cwd)?;
    if !is_same_dir(repo.root(), cwd) {
        return None;
    }
    let parent_rel = rel_posix_under(repo.root(), parent)?;
    let state = repo.read_state();
    if !state.has_healthy_catalog() {
        return None;
    }
    let prefix = if parent_rel.is_empty() {
        String::new()
    } else {
        // Resolve the indexed directory casing (handles Windows directory-name
        // case mismatches) and fall back to disk_siblings when unindexed.
        let dir_idx = state.lookup_dir_idx(&parent_rel)?;
        format!("{}/", state.dirs[dir_idx].rel_posix)
    };

    let file_start = if prefix.is_empty() {
        0
    } else {
        state
            .lex_order_indices
            .partition_point(|&index| state.files[index].rel_posix.as_str() < prefix.as_str())
    };
    // Fall back to bounded single-directory read_dir when the parent subtree
    // holds more entries than we are willing to scan from the flat index, so
    // case differences or large nested subdirs can never hide direct siblings.
    if state
        .lex_order_indices
        .get(file_start + MAX_INDEX_ENTRIES)
        .is_some_and(|&index| state.files[index].rel_posix.starts_with(&prefix))
    {
        return None;
    }

    let dir_start = if prefix.is_empty() {
        0
    } else {
        state
            .dirs
            .partition_point(|dir| cmp_dfs_posix(&dir.rel_posix, &prefix).is_lt())
    };
    if state
        .dirs
        .get(dir_start + MAX_INDEX_ENTRIES)
        .is_some_and(|dir| dir.rel_posix.starts_with(&prefix))
    {
        return None;
    }

    let mut candidates = Vec::new();
    for &index in &state.lex_order_indices[file_start..] {
        let rel = state.files[index].rel_posix.as_str();
        let Some(rest) = rel.strip_prefix(&prefix) else {
            break;
        };
        if !rest.contains('/') {
            candidates.push(rest.to_owned());
        }
    }
    for dir in &state.dirs[dir_start..] {
        let rel = dir.rel_posix.as_str();
        let Some(rest) = rel.strip_prefix(&prefix) else {
            break;
        };
        if !rest.contains('/') {
            candidates.push(rest.to_owned());
        }
    }
    if candidates.is_empty() {
        return None;
    }
    Some(candidates)
}

fn disk_siblings(parent: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(to_windows_io_path(parent).as_ref()) else {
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
            entry.file_name().into_string().ok()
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

    #[test]
    fn indexed_suggestions_survive_case_gap_and_large_sibling_subdir() {
        let temp = TempDir::new();
        fs::write(temp.0.join("README.md"), "# demo").unwrap();
        let big = temp.0.join("crates");
        fs::create_dir(&big).unwrap();
        for i in 0..560 {
            fs::write(big.join(format!("file_{i:03}.rs")), "").unwrap();
        }
        let small = temp.0.join("small");
        fs::create_dir_all(small.join("nested")).unwrap();
        fs::write(small.join("README.md"), "# small").unwrap();
        for i in 0..20 {
            fs::write(small.join("nested").join(format!("item_{i:02}.rs")), "").unwrap();
        }

        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(&temp.0);
        repo.sync_if_needed(false);

        // Large subtree exceeds MAX_INDEX_ENTRIES and falls back to bounded disk_siblings.
        assert_eq!(
            suggest_similar_paths(&temp.0.join("radme.md"), &temp.0, Some(&engine)),
            [temp.0.join("README.md")]
        );
        // Bounded subtree stays on indexed_siblings and still crosses ASCII case order.
        assert_eq!(
            suggest_similar_paths(&small.join("radme.md"), &temp.0, Some(&engine)),
            [small.join("README.md")]
        );
    }

    #[test]
    fn suggestions_honor_ancestor_ignore_across_outside_git_repo_and_windows_prefixes() {
        let ws = TempDir::new();
        let src = ws.0.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(ws.0.join(".antigravityignore"), "src/secret.rs\n").unwrap();
        fs::write(src.join(".gitignore"), "/anchored_secret.rs\n").unwrap();
        fs::write(src.join("secret.rs"), "").unwrap();
        fs::write(src.join("anchored_secret.rs"), "").unwrap();
        fs::write(src.join("visible.rs"), "").unwrap();

        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(&ws.0);
        repo.sync_if_needed(false);

        #[cfg(windows)]
        {
            let upper_root = PathBuf::from(ws.0.to_string_lossy().to_uppercase());
            let verbatim_cwd = PathBuf::from(format!(
                r"\\?\{}",
                strip_windows_verbatim(canonicalize_best_effort(&ws.0)).display()
            ));
            assert!(
                suggest_similar_paths(&upper_root.join("src/secrte.rs"), &ws.0, Some(&engine))
                    .is_empty()
            );
            assert!(
                suggest_similar_paths(
                    &src.join("anchored_secrte.rs"),
                    &verbatim_cwd,
                    Some(&engine)
                )
                .is_empty()
            );
            assert_eq!(
                suggest_similar_paths(&upper_root.join("src/visbile.rs"), &verbatim_cwd, None),
                [upper_root.join("src/visible.rs")]
            );
            // Subdirectory-only casing mismatch under warm index must still resolve via
            // case-folded directory lookup instead of returning an empty indexed set.
            assert_eq!(
                suggest_similar_paths(&ws.0.join("SRC/visbile.rs"), &ws.0, Some(&engine)),
                [ws.0.join("SRC/visible.rs")]
            );
            assert!(
                suggest_similar_paths(&ws.0.join("SRC/secrte.rs"), &ws.0, Some(&engine)).is_empty()
            );
        }

        // Paths outside `cwd` still honor their enclosing git repository ignore rules.
        let other = TempDir::new();
        fs::create_dir(other.0.join(".git")).unwrap();
        fs::create_dir(other.0.join("sub")).unwrap();
        fs::write(other.0.join(".antigravityignore"), "sub/private.rs\n").unwrap();
        fs::write(other.0.join("sub/private.rs"), "").unwrap();
        fs::write(other.0.join("sub/public.rs"), "").unwrap();

        assert!(suggest_similar_paths(&other.0.join("sub/privtae.rs"), &ws.0, None).is_empty());
        assert_eq!(
            suggest_similar_paths(&other.0.join("sub/pubilc.rs"), &ws.0, None),
            [other.0.join("sub/public.rs")]
        );
    }
}
