//! Bounded, gitignore-aware directory expansion for `quick_outline`.

use agyrs_core::AstAnalyzer;
use agyrs_core::ignore_rules::{
    ANTIGRAVITY_IGNORE_FILENAME, STANDARD_IGNORE_FILENAMES, path_has_default_ignored_segment,
    path_has_hidden_segment,
};
use agyrs_core::lang::{is_lockfile_path, is_minified_asset_path};
use agyrs_core::paths::{
    canonicalize_best_effort, default_ignored_dir, find_git_root, has_windows_ntfs_ads,
    is_windows_reserved_device_path, normalize_lexical, rel_posix_under, resolve_checked_path,
    strip_windows_verbatim, strip_windows_verbatim_if_short, to_display_rel_path, to_posix_path,
    to_windows_io_path,
};
use agyrs_core::workspace::{
    FileFingerprint, WorkspaceEngine, cmp_dfs_posix, is_agy_transient_file,
};
use ignore::WalkBuilder;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Maximum number of supported source files expanded from directory paths in one call.
pub const MAX_DIR_OUTLINE_FILES: usize = 200;
const MAX_DIR_OUTLINE_DEPTH: usize = 32;
const DEFAULT_DIR_WALK_MAX_DIRS: usize = 20_000;
const DEFAULT_DIR_WALK_TIMEOUT_MS: u64 = 12_000;
const MAX_DIR_SCAN_CANDIDATES: usize = 4_000;

#[derive(Debug, Clone)]
pub(crate) enum OutlineTarget {
    File {
        abs_path: PathBuf,
        rel_display: String,
        from_dir: bool,
        fingerprint: Option<FileFingerprint>,
        ram_text: Option<(agyrs_core::workspace::FileChangeStamp, Arc<str>)>,
        canonical_path: Option<PathBuf>,
    },
    EmptyDir {
        display_path: String,
    },
    Invalid {
        header_label: String,
        error: String,
    },
}

#[derive(Debug, Default)]
pub(crate) struct ExpandedOutlineTargets {
    pub targets: Vec<OutlineTarget>,
    pub has_dir: bool,
    pub incomplete_reasons: Vec<String>,
}

struct WalkedOutlineFile {
    rel_display: String,
    abs_path: PathBuf,
    canonical_path: PathBuf,
    fingerprint: Option<FileFingerprint>,
    ram_text: Option<(agyrs_core::workspace::FileChangeStamp, Arc<str>)>,
}

struct DirWalkOutcome {
    files: Vec<WalkedOutlineFile>,
    candidate_cap_hit: bool,
    dirs_cap_hit: bool,
    timed_out: bool,
    skipped_errors: usize,
    missing_grammars: std::collections::BTreeSet<&'static str>,
}

#[inline]
pub(crate) fn dedup_key_from_canonical(canon: &Path) -> String {
    canon.to_string_lossy().to_ascii_lowercase()
}

fn canon_dedup_key(path: &Path) -> (PathBuf, String) {
    let canon = canonicalize_best_effort(path);
    let key = dedup_key_from_canonical(&canon);
    (canon, key)
}

fn dir_targets_segment_or_external_leaf(
    dir_abs: &Path,
    canon_dir: &Path,
    base_cwd: &Path,
    segment_pred: fn(&str) -> bool,
    leaf_pred: fn(&str) -> bool,
) -> bool {
    let lex_rel = rel_posix_under(base_cwd, dir_abs);
    if lex_rel
        .as_deref()
        .is_some_and(|rel| !rel.is_empty() && segment_pred(rel))
    {
        return true;
    }
    let canon_base = canonicalize_best_effort(base_cwd);
    let canon_rel = rel_posix_under(&canon_base, canon_dir);
    if canon_rel
        .as_deref()
        .is_some_and(|rel| !rel.is_empty() && segment_pred(rel))
    {
        return true;
    }
    if lex_rel.is_some() || canon_rel.is_some() {
        return false;
    }
    dir_abs
        .file_name()
        .is_some_and(|name| leaf_pred(name.to_string_lossy().as_ref()))
}

fn dir_targets_explicit_hidden(dir_abs: &Path, canon_dir: &Path, base_cwd: &Path) -> bool {
    dir_targets_segment_or_external_leaf(
        dir_abs,
        canon_dir,
        base_cwd,
        path_has_hidden_segment,
        |name| name.starts_with('.'),
    )
}

fn dir_penetrates_ignored(
    dir_abs: &Path,
    canon_dir: &Path,
    base_cwd: &Path,
    explicit_hidden: bool,
) -> bool {
    explicit_hidden
        || dir_targets_segment_or_external_leaf(
            dir_abs,
            canon_dir,
            base_cwd,
            path_has_default_ignored_segment,
            default_ignored_dir,
        )
}

fn try_walk_dir_from_workspace(
    dir_abs: &Path,
    canon_dir: &Path,
    base_cwd: &Path,
    analyzer: &dyn AstAnalyzer,
    engine: &WorkspaceEngine,
    max_scan_candidates: usize,
) -> Option<DirWalkOutcome> {
    let repo = engine.get_tracked_or_persistent_repo(canon_dir)?;
    repo.sync_if_needed(false);

    let norm_dir = normalize_lexical(&strip_windows_verbatim(dir_abs.to_path_buf()));
    let lex_rel = rel_posix_under(repo.root(), &norm_dir).or_else(|| {
        let norm_base = normalize_lexical(&strip_windows_verbatim(base_cwd.to_path_buf()));
        if std::fs::symlink_metadata(to_windows_io_path(&norm_base).as_ref())
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return None;
        }
        let canon_base = canonicalize_best_effort(base_cwd);
        let base_rel = rel_posix_under(repo.root(), &canon_base)?;
        let sub_rel = rel_posix_under(&norm_base, &norm_dir)?;
        Some(if base_rel.is_empty() {
            sub_rel
        } else if sub_rel.is_empty() {
            base_rel
        } else {
            format!("{base_rel}/{sub_rel}")
        })
    })?;
    let dir_rel = rel_posix_under(repo.root(), canon_dir)?;
    let same_rel = lex_rel.eq_ignore_ascii_case(&dir_rel);
    if !same_rel {
        return None;
    }
    let state = repo.read_state();
    if !state.initialized
        || state.has_symlinks_in_scope(&dir_rel)
        || state.has_symlinks_in_scope(&lex_rel)
        || state.catalog_truncated
        || state.unreachable_dirs > 0
        || state.skipped_errors > 0
        || (repo.is_ephemeral() && !state.watcher_active)
    {
        return None;
    }

    // Hidden or default-ignored subdirectories are excluded from the default catalog,
    // and external symlinked roots require disk walk semantics; fall back to disk walk.
    if dir_targets_explicit_hidden(dir_abs, canon_dir, base_cwd)
        || (!dir_rel.is_empty()
            && (path_has_hidden_segment(&dir_rel) || path_has_default_ignored_segment(&dir_rel)))
    {
        return None;
    }
    if dir_abs != canon_dir
        && std::fs::symlink_metadata(to_windows_io_path(dir_abs).as_ref())
            .is_ok_and(|m| m.file_type().is_symlink())
    {
        return None;
    }
    let dir_prefix = if dir_rel.is_empty() {
        String::new()
    } else {
        format!("{dir_rel}/")
    };
    let canon_base = canonicalize_best_effort(base_cwd);
    let same_base_as_dir = canon_dir == base_cwd
        || canon_dir == canon_base
        || rel_posix_under(base_cwd, repo.root()).is_some_and(|r| r.is_empty())
        || rel_posix_under(&canon_base, repo.root()).is_some_and(|r| r.is_empty());

    let mut files: Vec<WalkedOutlineFile> = Vec::with_capacity(MAX_DIR_OUTLINE_FILES.min(256));
    let mut missing_grammars = std::collections::BTreeSet::new();
    let mut file_count = 0usize;
    let mut candidate_cap_hit = false;

    for f in &state.files {
        let rel_under_dir = if dir_prefix.is_empty() {
            f.rel_posix.as_str()
        } else if let Some(rest) = f.rel_posix.strip_prefix(&dir_prefix) {
            rest
        } else {
            continue;
        };
        // `WalkBuilder::max_depth(Some(32))` counts direct children as depth 1 (0 slashes).
        if rel_under_dir.bytes().filter(|&b| b == b'/').count() >= MAX_DIR_OUTLINE_DEPTH {
            continue;
        }
        if is_lockfile_path(&f.abs_path) || is_minified_asset_path(&f.abs_path) {
            continue;
        }
        if !analyzer.is_supported_path(&f.abs_path) {
            if let Some(name) = agyrs_core::lang::missing_grammar(analyzer, &f.abs_path) {
                missing_grammars.insert(name);
            }
            continue;
        }
        file_count += 1;
        if file_count > max_scan_candidates {
            candidate_cap_hit = true;
            break;
        }
        let rel_display = if same_base_as_dir && dir_prefix.is_empty() {
            f.rel_posix.clone()
        } else if canon_dir == base_cwd || canon_dir == canon_base {
            rel_under_dir.to_string()
        } else {
            display_path_for_walked_file(base_cwd, &canon_base, &f.abs_path)
        };
        let abs_for_target = if dir_abs == canon_dir {
            f.abs_path.clone()
        } else {
            let clean_dir = strip_windows_verbatim(dir_abs.to_path_buf());
            let joined = clean_dir.join(rel_under_dir.replace('/', "\\"));
            strip_windows_verbatim_if_short(to_windows_io_path(&joined).into_owned())
        };
        files.push(WalkedOutlineFile {
            rel_display,
            abs_path: abs_for_target,
            canonical_path: f.abs_path.clone(),
            fingerprint: Some(f.fingerprint),
            ram_text: f.text.clone().map(|text| (f.stamp, text)),
        });
    }

    // `state.files` is already sorted by `cmp_dfs_posix`; only re-sort if display base reordered it.
    if !same_base_as_dir
        && files
            .windows(2)
            .any(|w| cmp_dfs_posix(&w[0].rel_display, &w[1].rel_display).is_gt())
    {
        files.sort_unstable_by(|a, b| cmp_dfs_posix(&a.rel_display, &b.rel_display));
    }

    Some(DirWalkOutcome {
        files,
        candidate_cap_hit,
        dirs_cap_hit: false,
        timed_out: false,
        skipped_errors: 0,
        missing_grammars,
    })
}

fn display_path_for_walked_file(base_cwd: &Path, canon_base: &Path, path: &Path) -> String {
    rel_posix_under(base_cwd, path)
        .or_else(|| rel_posix_under(canon_base, path))
        .unwrap_or_else(|| to_posix_path(&path.to_string_lossy()))
}

fn walk_supported_dir_with_candidate_cap(
    dir_abs: &Path,
    canon_dir: &Path,
    base_cwd: &Path,
    analyzer: &dyn AstAnalyzer,
    max_scan_candidates: usize,
) -> DirWalkOutcome {
    let canon_base = canonicalize_best_effort(base_cwd);
    let in_git_repo = find_git_root(dir_abs).is_some();
    let explicit_hidden = dir_targets_explicit_hidden(dir_abs, canon_dir, base_cwd);
    let penetrate_ignored = dir_penetrates_ignored(dir_abs, canon_dir, base_cwd, explicit_hidden);

    let mut builder = WalkBuilder::new(dir_abs);
    builder
        .max_depth(Some(MAX_DIR_OUTLINE_DEPTH))
        .follow_links(false)
        .hidden(!explicit_hidden)
        .ignore(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(in_git_repo && !penetrate_ignored)
        .parents(in_git_repo && !penetrate_ignored)
        .add_custom_ignore_filename(ANTIGRAVITY_IGNORE_FILENAME)
        .require_git(false)
        // Single-threaded sorted pre-order DFS visits files in exact `cmp_dfs_posix` order,
        // guaranteeing deterministic candidate selection even when `max_scan_candidates` is hit.
        .sort_by_file_name(|a, b| {
            a.to_string_lossy()
                .cmp(&b.to_string_lossy())
                .then_with(|| a.cmp(b))
        });

    if !in_git_repo
        && !penetrate_ignored
        && rel_posix_under(base_cwd, dir_abs).is_some_and(|r| !r.is_empty())
    {
        let mut ancestor_ignores = Vec::new();
        let mut cur = dir_abs.parent();
        while let Some(dir) = cur {
            for ignore_name in STANDARD_IGNORE_FILENAMES {
                let candidate = dir.join(ignore_name);
                if candidate.is_file() {
                    ancestor_ignores.push(candidate);
                }
            }
            if dir == base_cwd || rel_posix_under(base_cwd, dir).is_none_or(|r| r.is_empty()) {
                break;
            }
            cur = dir.parent();
        }
        for ignore_file in ancestor_ignores.into_iter().rev() {
            let _ = builder.add_ignore(ignore_file);
        }
    }

    let overrides = agyrs_core::ignore_rules::RootIgnore::directory_overrides(base_cwd);
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        if entry.file_type().is_some_and(|ft| ft.is_dir()) {
            let name = entry.file_name().to_string_lossy();
            if (default_ignored_dir(&name) && !overrides.allows_default_dir(entry.path()))
                || (explicit_hidden && name.starts_with('.'))
            {
                return false;
            }
        }
        true
    });

    let mut files: Vec<WalkedOutlineFile> = Vec::new();
    let mut dir_count = 0usize;
    let mut missing_grammars = std::collections::BTreeSet::new();
    let mut file_count = 0usize;
    let mut skipped_errors = 0usize;
    let mut candidate_cap_hit = false;
    let mut dirs_cap_hit = false;
    let mut timed_out = false;
    let deadline = Instant::now() + Duration::from_millis(DEFAULT_DIR_WALK_TIMEOUT_MS);
    let mut step_counter = 0usize;

    for entry_res in builder.build() {
        step_counter += 1;
        if step_counter.is_multiple_of(64) && Instant::now() >= deadline {
            timed_out = true;
            break;
        }

        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => {
                skipped_errors += 1;
                continue;
            }
        };
        if entry.depth() == 0 || entry.path_is_symlink() {
            continue;
        }
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            dir_count += 1;
            if dir_count > DEFAULT_DIR_WALK_MAX_DIRS {
                dirs_cap_hit = true;
                break;
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }

        let file_name = entry.file_name().to_string_lossy();
        if is_agy_transient_file(&file_name) {
            continue;
        }

        let path = entry.path();
        if is_lockfile_path(path) || is_minified_asset_path(path) {
            continue;
        }
        if !analyzer.is_supported_path(path) {
            if let Some(name) = agyrs_core::lang::missing_grammar(analyzer, path) {
                missing_grammars.insert(name);
            }
            continue;
        }

        file_count += 1;
        if file_count > max_scan_candidates {
            candidate_cap_hit = true;
            break;
        }

        let display_rel = display_path_for_walked_file(base_cwd, &canon_base, path);
        // `follow_links(false)` + skipping symlinks means `canon_dir.join(rel)` is already canonical,
        // avoiding up to 4,000 per-file `canonicalize` syscalls during directory expansion.
        let canonical_path = path
            .strip_prefix(dir_abs)
            .map(|rel| canon_dir.join(rel))
            .unwrap_or_else(|_| canonicalize_best_effort(path));
        files.push(WalkedOutlineFile {
            rel_display: display_rel,
            abs_path: path.to_path_buf(),
            canonical_path,
            fingerprint: None,
            ram_text: None,
        });
    }

    files.sort_unstable_by(|a, b| cmp_dfs_posix(&a.rel_display, &b.rel_display));

    DirWalkOutcome {
        files,
        candidate_cap_hit,
        dirs_cap_hit,
        timed_out,
        skipped_errors,
        missing_grammars,
    }
}

pub(crate) fn expand_outline_paths(
    raw_paths: &[String],
    base_cwd: &Path,
    analyzer: &dyn AstAnalyzer,
    workspace_engine: Option<&WorkspaceEngine>,
) -> ExpandedOutlineTargets {
    expand_outline_paths_with_caps_and_engine(
        raw_paths,
        base_cwd,
        analyzer,
        MAX_DIR_OUTLINE_FILES,
        MAX_DIR_SCAN_CANDIDATES,
        workspace_engine,
    )
}

pub(crate) fn expand_outline_paths_with_cap(
    raw_paths: &[String],
    base_cwd: &Path,
    analyzer: &dyn AstAnalyzer,
    dir_file_cap: usize,
    workspace_engine: Option<&WorkspaceEngine>,
) -> ExpandedOutlineTargets {
    expand_outline_paths_with_caps_and_engine(
        raw_paths,
        base_cwd,
        analyzer,
        dir_file_cap,
        MAX_DIR_SCAN_CANDIDATES,
        workspace_engine,
    )
}

#[cfg(test)]
pub(crate) fn expand_outline_paths_with_caps(
    raw_paths: &[String],
    base_cwd: &Path,
    analyzer: &dyn AstAnalyzer,
    dir_file_cap: usize,
    max_scan_candidates: usize,
) -> ExpandedOutlineTargets {
    expand_outline_paths_with_caps_and_engine(
        raw_paths,
        base_cwd,
        analyzer,
        dir_file_cap,
        max_scan_candidates,
        None,
    )
}

pub(crate) fn expand_outline_paths_with_caps_and_engine(
    raw_paths: &[String],
    base_cwd: &Path,
    analyzer: &dyn AstAnalyzer,
    dir_file_cap: usize,
    max_scan_candidates: usize,
    workspace_engine: Option<&WorkspaceEngine>,
) -> ExpandedOutlineTargets {
    let mut out = ExpandedOutlineTargets::default();
    let mut seen_canon: HashSet<String> = HashSet::new();
    let mut omitted_canon: HashSet<String> = HashSet::new();
    let mut dir_files_added = 0usize;
    let mut omitted_by_cap = 0usize;
    let mut hit_candidate_cap = false;
    let mut hit_dirs_cap = false;
    let mut hit_timeout = false;
    let mut walk_errors = 0usize;

    for raw_path in raw_paths {
        if raw_path.contains(['\0', '\r', '\n']) {
            out.targets.push(OutlineTarget::Invalid {
                header_label: format!("{raw_path:?}"),
                error: format!("Path contains invalid control characters: {raw_path:?}"),
            });
            continue;
        }
        let abs_path = match resolve_checked_path(raw_path, base_cwd) {
            Ok(p) => p,
            Err(err) => {
                let msg = err.strip_prefix("Error: ").unwrap_or(&err).to_string();
                out.targets.push(OutlineTarget::Invalid {
                    header_label: raw_path.clone(),
                    error: msg,
                });
                continue;
            }
        };
        let display_path = to_display_rel_path(base_cwd, &abs_path);
        if is_windows_reserved_device_path(&abs_path.to_string_lossy()) {
            out.targets.push(OutlineTarget::Invalid {
                header_label: display_path.clone(),
                error: format!("Refusing to read Windows reserved device path: {display_path}"),
            });
            continue;
        }
        if has_windows_ntfs_ads(&abs_path.to_string_lossy()) {
            out.targets.push(OutlineTarget::Invalid {
                header_label: display_path.clone(),
                error: format!(
                    "Refusing to read Windows NTFS alternate data stream path: {display_path}"
                ),
            });
            continue;
        }

        let abs_io = to_windows_io_path(&abs_path);
        let meta = match std::fs::metadata(abs_io.as_ref()) {
            Ok(m) => m,
            Err(e) => {
                out.targets.push(OutlineTarget::Invalid {
                    header_label: display_path.clone(),
                    error: crate::format_path_io_error_with_suggestion(
                        &e,
                        &display_path,
                        &abs_path,
                        base_cwd,
                        workspace_engine,
                    ),
                });
                continue;
            }
        };

        if meta.is_dir() {
            out.has_dir = true;
            let canon_dir = canonicalize_best_effort(&abs_path);
            let walk = workspace_engine
                .and_then(|engine| {
                    try_walk_dir_from_workspace(
                        &abs_path,
                        &canon_dir,
                        base_cwd,
                        analyzer,
                        engine,
                        max_scan_candidates,
                    )
                })
                .unwrap_or_else(|| {
                    walk_supported_dir_with_candidate_cap(
                        &abs_path,
                        &canon_dir,
                        base_cwd,
                        analyzer,
                        max_scan_candidates,
                    )
                });
            hit_candidate_cap |= walk.candidate_cap_hit;
            hit_dirs_cap |= walk.dirs_cap_hit;
            hit_timeout |= walk.timed_out;
            walk_errors += walk.skipped_errors;
            for &name in &walk.missing_grammars {
                let error = agyrs_core::lang::grammar_unavailable(name);
                if walk.files.is_empty() {
                    out.targets.push(OutlineTarget::Invalid {
                        header_label: display_path.clone(),
                        error,
                    });
                } else if !out.incomplete_reasons.contains(&error) {
                    out.incomplete_reasons.push(error);
                }
            }

            let single_input = raw_paths.len() == 1;
            let mut added_for_this_dir = 0usize;
            let mut omitted_for_this_dir = 0usize;
            let mut deduped_for_this_dir = 0usize;
            if single_input {
                for wf in walk.files {
                    if dir_files_added >= dir_file_cap {
                        omitted_by_cap += 1;
                        omitted_for_this_dir += 1;
                        continue;
                    }
                    dir_files_added += 1;
                    added_for_this_dir += 1;
                    out.targets.push(OutlineTarget::File {
                        abs_path: wf.abs_path,
                        rel_display: wf.rel_display,
                        from_dir: true,
                        fingerprint: wf.fingerprint,
                        ram_text: wf.ram_text,
                        canonical_path: Some(wf.canonical_path),
                    });
                }
            } else {
                for wf in walk.files {
                    let key = dedup_key_from_canonical(&wf.canonical_path);
                    if seen_canon.contains(&key) {
                        deduped_for_this_dir += 1;
                        continue;
                    }
                    if dir_files_added >= dir_file_cap {
                        if omitted_canon.insert(key) {
                            omitted_by_cap += 1;
                        }
                        omitted_for_this_dir += 1;
                        continue;
                    }
                    seen_canon.insert(key);
                    dir_files_added += 1;
                    added_for_this_dir += 1;
                    out.targets.push(OutlineTarget::File {
                        abs_path: wf.abs_path,
                        rel_display: wf.rel_display,
                        from_dir: true,
                        fingerprint: wf.fingerprint,
                        ram_text: wf.ram_text,
                        canonical_path: Some(wf.canonical_path),
                    });
                }
            }

            if added_for_this_dir == 0
                && omitted_for_this_dir == 0
                && deduped_for_this_dir == 0
                && !walk.dirs_cap_hit
                && !walk.timed_out
                && walk.skipped_errors == 0
                && walk.missing_grammars.is_empty()
            {
                out.targets.push(OutlineTarget::EmptyDir { display_path });
            }
        } else {
            let (canon_path, key) = canon_dedup_key(&abs_path);
            if seen_canon.insert(key.clone()) {
                if omitted_canon.remove(&key) {
                    omitted_by_cap = omitted_by_cap.saturating_sub(1);
                }
                out.targets.push(OutlineTarget::File {
                    abs_path: strip_windows_verbatim_if_short(
                        to_windows_io_path(&abs_path).into_owned(),
                    ),
                    rel_display: display_path,
                    from_dir: false,
                    fingerprint: None,
                    ram_text: None,
                    canonical_path: Some(canon_path),
                });
            }
        }
    }

    if omitted_by_cap > 0 || hit_candidate_cap {
        let more_label = if hit_candidate_cap {
            format!("{omitted_by_cap}+ more omitted")
        } else {
            format!("{omitted_by_cap} more omitted")
        };
        out.incomplete_reasons.push(format!(
            "capped at {dir_file_cap} supported files ({more_label})"
        ));
    }
    if hit_dirs_cap {
        out.incomplete_reasons.push(format!(
            "directory limit {DEFAULT_DIR_WALK_MAX_DIRS} reached"
        ));
    }
    if hit_timeout {
        out.incomplete_reasons.push(format!(
            "walk timed out after {}s",
            DEFAULT_DIR_WALK_TIMEOUT_MS / 1000
        ));
    }
    if walk_errors > 0 {
        out.incomplete_reasons
            .push(format!("{walk_errors} unreadable entries skipped"));
    }

    out
}

#[cfg(test)]
mod junction_subdir_tests {
    use super::try_walk_dir_from_workspace;
    use crate::TreeSitterAstAnalyzer;
    use agyrs_core::paths::canonicalize_best_effort;
    use agyrs_core::workspace::WorkspaceEngine;
    use std::fs;
    use std::process::Command;

    #[test]
    fn try_walk_dir_from_workspace_falls_back_through_junction_subdirectory() {
        let base =
            std::env::temp_dir().join(format!("agyrs-outline-junc-sub-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let real_sub = base.join("real").join("sub");
        fs::create_dir_all(&real_sub).unwrap();
        fs::write(real_sub.join("a.rs"), "pub fn alpha() {}\n").unwrap();
        let alias = base.join("alias");
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &alias.to_string_lossy(),
                &base.join("real").to_string_lossy(),
            ])
            .status()
            .expect("spawn mklink");
        assert!(status.success(), "mklink /J failed");

        let engine = WorkspaceEngine::new_default();
        let repo = engine.get_or_create_repo(&base);
        repo.sync_if_needed(true);

        let dir_abs = alias.join("sub");
        let canon_dir = canonicalize_best_effort(&dir_abs);
        let outcome = try_walk_dir_from_workspace(
            &dir_abs,
            &canon_dir,
            &base,
            &TreeSitterAstAnalyzer,
            &engine,
            100,
        );
        assert!(
            outcome.is_none(),
            "traversing into a junction subdirectory must fall back to disk walk"
        );
        drop(repo);
        let _ = fs::remove_dir_all(&base);
    }
}
