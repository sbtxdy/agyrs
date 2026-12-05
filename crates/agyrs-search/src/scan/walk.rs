//! Workspace directory traversal backed by `ignore::WalkBuilder`, with `.gitignore` support,
//! explicit-path penetration into ignored directories, and canonical symlink deduplication.

use super::glob_filter::ParsedGlobFilter;
use crate::parse::types::{
    GlobKind, MAX_MAX_DEPTH, MAX_SKIP_SAMPLES, QueryBudget, relative_prefix,
};
use agyrs_core::ignore_rules::{ANTIGRAVITY_IGNORE_FILENAME, STANDARD_IGNORE_FILENAMES};
use agyrs_core::paths::{
    DEFAULT_IGNORE_DIRS, canonicalize_best_effort, find_git_root, rel_posix_under,
    strip_windows_verbatim, to_posix_path,
};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{DirEntry, WalkBuilder, WalkState};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

const MAX_WALK_DEPTH: usize = MAX_MAX_DEPTH;

fn cmp_dfs_posix(a: &str, b: &str) -> std::cmp::Ordering {
    let a_trim = a.trim_end_matches('/');
    let b_trim = b.trim_end_matches('/');
    a_trim
        .split('/')
        .cmp(b_trim.split('/'))
        .then_with(|| a.cmp(b))
}

fn is_agy_transient_file(name: &str) -> bool {
    name.starts_with(".agy-lock-")
        || (name.starts_with('.')
            && (name.contains(".agy-tmp-")
                || name.contains(".agy-bak-")
                || name.contains(".agy-rb-")))
}

pub struct WalkOptions<'a> {
    pub search_root: &'a Path,
    pub base_cwd: &'a Path,
    pub explicit_path: bool,
    pub include_ignored: bool,
    pub include_hidden: bool,
    pub unignored_dirs: HashSet<String>,
    pub exclude_filters: Vec<ParsedGlobFilter>,
    pub max_files: usize,
    pub max_depth: Option<usize>,
    pub budget: &'a QueryBudget,
    pub kind: GlobKind,
}

#[derive(Debug, Default)]
pub struct WalkResult {
    pub files: Vec<String>,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub dirs_truncated: bool,
    pub unreachable_dirs: usize,
    pub unreachable_dir_samples: Vec<String>,
    pub skipped_errors: usize,
    pub skipped_samples: Vec<String>,
}

pub(crate) fn path_ignored_by_ancestor_gitignore(search_root: &Path, base_cwd: &Path) -> bool {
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

pub(crate) fn explicit_path_penetrates_ignored(search_root: &Path, base_cwd: &Path) -> bool {
    if let Some(rel) = relative_prefix(base_cwd, search_root) {
        for seg in rel.split('/').filter(|s| !s.is_empty()) {
            if seg.starts_with('.') || DEFAULT_IGNORE_DIRS.contains(&seg) {
                return true;
            }
        }
    } else if let Some(name) = search_root.file_name().map(|n| n.to_string_lossy())
        && (name.starts_with('.') || DEFAULT_IGNORE_DIRS.contains(&name.as_ref()))
    {
        return true;
    }

    path_ignored_by_ancestor_gitignore(search_root, base_cwd)
}

fn resolve_walk_canon_path(
    path: &Path,
    search_root: &Path,
    canon_root: &Path,
    has_symlink_dirs: &AtomicBool,
    symlink_dirs: &Mutex<Vec<(PathBuf, PathBuf)>>,
) -> PathBuf {
    if has_symlink_dirs.load(Ordering::Relaxed) {
        let links = symlink_dirs.lock();
        let mut best: Option<(usize, PathBuf)> = None;
        for (link_dir, target_dir) in links.iter() {
            if let Ok(suffix) = path.strip_prefix(link_dir) {
                let prefix_len = link_dir.as_os_str().len();
                if best.as_ref().is_none_or(|(len, _)| prefix_len > *len) {
                    best = Some((prefix_len, target_dir.join(suffix)));
                }
            }
        }
        if let Some((_, resolved)) = best {
            return resolved;
        }
    }
    path.strip_prefix(search_root)
        .map(|rel| canon_root.join(rel))
        .unwrap_or_else(|_| path.to_path_buf())
}

enum WalkEntry {
    Dir(String),
    File(String),
}

fn classify_walk_entry(entry: &DirEntry, search_root: &Path, kind: GlobKind) -> Option<WalkEntry> {
    if entry.depth() == 0 {
        return None;
    }
    let ft = entry.file_type()?;
    if ft.is_dir() {
        if kind == GlobKind::File {
            return None;
        }
        let rel = entry.path().strip_prefix(search_root).ok()?;
        let clean = to_posix_path(&rel.to_string_lossy())
            .trim_end_matches('/')
            .to_string();
        return (!clean.is_empty()).then_some(WalkEntry::Dir(clean));
    }
    if kind == GlobKind::Directory || !ft.is_file() {
        return None;
    }
    if is_agy_transient_file(&entry.file_name().to_string_lossy()) {
        return None;
    }
    let rel = entry.path().strip_prefix(search_root).ok()?;
    let rel_posix = to_posix_path(&rel.to_string_lossy());
    (!rel_posix.is_empty()).then_some(WalkEntry::File(rel_posix))
}

fn record_walk_error(
    result: &mut WalkResult,
    seen_errors: &mut HashSet<String>,
    is_unreachable_dir: bool,
    label: String,
) {
    if seen_errors.insert(label.clone()) {
        if is_unreachable_dir {
            result.unreachable_dirs += 1;
            if result.unreachable_dir_samples.len() < MAX_SKIP_SAMPLES {
                result.unreachable_dir_samples.push(label);
            }
        } else {
            result.skipped_errors += 1;
            if result.skipped_samples.len() < MAX_SKIP_SAMPLES {
                result.skipped_samples.push(label);
            }
        }
    }
}

fn unwrap_ignore_error_path(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, err } => {
            unwrap_ignore_error_path(err).or(Some(path.as_path()))
        }
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            unwrap_ignore_error_path(err)
        }
        _ => None,
    }
}

fn unwrap_ignore_io_kind(err: &ignore::Error) -> Option<std::io::ErrorKind> {
    match err {
        ignore::Error::Io(io_err) => Some(io_err.kind()),
        ignore::Error::WithPath { err, .. }
        | ignore::Error::WithDepth { err, .. }
        | ignore::Error::WithLineNumber { err, .. } => unwrap_ignore_io_kind(err),
        _ => None,
    }
}

fn classify_single_walk_error(err: &ignore::Error, search_root: &Path) -> Option<(bool, String)> {
    if matches!(err, ignore::Error::Loop { .. }) {
        return None;
    }
    let err_path = unwrap_ignore_error_path(err);
    let is_dir = err_path.is_some_and(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()));
    if is_dir && let Some(p) = err_path {
        let rel = p
            .strip_prefix(search_root)
            .ok()
            .map(|r| to_posix_path(&r.to_string_lossy()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| to_posix_path(&p.to_string_lossy()));
        let reason = match unwrap_ignore_io_kind(err) {
            Some(std::io::ErrorKind::PermissionDenied) => "EACCES".to_string(),
            Some(kind) => kind.to_string(),
            None => err.to_string(),
        };
        return Some((true, format!("{rel}/ ({reason})")));
    }
    Some((false, err.to_string()))
}

fn collect_walk_errors(err: &ignore::Error, search_root: &Path, out: &mut Vec<(bool, String)>) {
    match err {
        ignore::Error::Loop { .. } => {}
        ignore::Error::Partial(errs) => {
            for sub in errs {
                collect_walk_errors(sub, search_root, out);
            }
        }
        other => {
            if let Some(entry) = classify_single_walk_error(other, search_root) {
                out.push(entry);
            }
        }
    }
}

pub fn walk_files<F>(opts: &WalkOptions<'_>, file_filter: F) -> WalkResult
where
    F: Fn(&str, bool) -> bool + Sync,
{
    let mut result = WalkResult::default();
    if opts.budget.is_cancelled() {
        result.cancelled = true;
        result.truncated = true;
        return result;
    }
    let walk_deadline = opts.budget.effective_walk_deadline();
    if Instant::now() >= walk_deadline {
        result.truncated = true;
        result.timed_out = true;
        return result;
    }

    let penetrate_ignored = !opts.include_ignored
        && if opts.explicit_path {
            explicit_path_penetrates_ignored(opts.search_root, opts.base_cwd)
        } else {
            path_ignored_by_ancestor_gitignore(opts.search_root, opts.base_cwd)
        };
    let in_git_repo = find_git_root(opts.search_root).is_some();

    let mut ancestor_ignores: Vec<Gitignore> = Vec::new();
    let effective_depth = opts.max_depth.unwrap_or(MAX_WALK_DEPTH).min(MAX_WALK_DEPTH);
    let mut builder = WalkBuilder::new(opts.search_root);
    builder
        .max_depth(Some(effective_depth))
        .follow_links(true)
        .sort_by_file_name(OsStr::cmp);

    if opts.include_ignored {
        builder
            .hidden(false)
            .parents(false)
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false);
    } else if in_git_repo {
        builder
            .hidden(!opts.include_hidden)
            .parents(!penetrate_ignored)
            .ignore(true)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .add_custom_ignore_filename(ANTIGRAVITY_IGNORE_FILENAME)
            .require_git(true);
    } else {
        builder
            .hidden(!opts.include_hidden)
            .parents(false)
            .ignore(true)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(false)
            .add_custom_ignore_filename(ANTIGRAVITY_IGNORE_FILENAME)
            .require_git(false);
        let canon_base = canonicalize_best_effort(opts.base_cwd);
        let canon_search = canonicalize_best_effort(opts.search_root);
        if !penetrate_ignored
            && rel_posix_under(&canon_base, &canon_search).is_some_and(|r| !r.is_empty())
        {
            let mut seen_ig_errors: HashSet<String> = HashSet::new();
            let mut cur = opts.search_root.parent();
            while let Some(dir) = cur {
                let mut ig_builder = GitignoreBuilder::new(dir);
                let mut added_any = false;
                for ignore_name in STANDARD_IGNORE_FILENAMES {
                    let ancestor_ignore = dir.join(ignore_name);
                    if ancestor_ignore.is_file() {
                        match ig_builder.add(&ancestor_ignore) {
                            None | Some(ignore::Error::Partial(_)) => added_any = true,
                            Some(err) => {
                                record_walk_error(
                                    &mut result,
                                    &mut seen_ig_errors,
                                    false,
                                    err.to_string(),
                                );
                            }
                        }
                    }
                }
                if added_any && let Ok(gi) = ig_builder.build() {
                    ancestor_ignores.push(gi);
                }
                let canon_dir = canonicalize_best_effort(dir);
                if canon_dir == canon_base
                    || rel_posix_under(&canon_base, &canon_dir).is_none_or(|r| r.is_empty())
                {
                    break;
                }
                cur = dir.parent();
            }
        }
    }

    let filter_ancestor_ignores = Arc::new(ancestor_ignores);
    let canon_root = canonicalize_best_effort(opts.search_root);
    let visited_shards: Arc<[Mutex<HashSet<PathBuf>>; 16]> =
        Arc::new(std::array::from_fn(|_| Mutex::new(HashSet::new())));
    let shard_for = |p: &Path| -> usize {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        p.hash(&mut h);
        (h.finish() as usize) & 15
    };
    visited_shards[shard_for(&canon_root)]
        .lock()
        .insert(canon_root.clone());

    let symlink_dirs: Arc<Mutex<Vec<(PathBuf, PathBuf)>>> = Arc::new(Mutex::new(Vec::new()));
    let has_symlink_dirs = Arc::new(AtomicBool::new(false));
    let visited_dir_count = Arc::new(AtomicUsize::new(1));
    let deadline_ticks = Arc::new(AtomicUsize::new(0));
    let dirs_truncated_flag = Arc::new(AtomicBool::new(false));
    let timed_out_flag = Arc::new(AtomicBool::new(false));
    let cancelled_flag = Arc::new(AtomicBool::new(false));
    let cancel_token = opts.budget.cancel.clone();

    let filter_search_root = opts.search_root.to_path_buf();
    let filter_canon_root = canon_root.clone();
    let filter_include_ignored = opts.include_ignored;
    let filter_unignored = opts.unignored_dirs.clone();
    let filter_exclude_filters = opts.exclude_filters.clone();
    let filter_rel_prefix =
        relative_prefix(opts.base_cwd, opts.search_root).filter(|p| !p.is_empty());
    let filter_files_only = opts.kind == GlobKind::File;
    let filter_max_dirs = opts.budget.walk_max_dirs;
    let filter_visited_shards = Arc::clone(&visited_shards);
    let filter_symlink_dirs = Arc::clone(&symlink_dirs);
    let filter_has_symlinks = Arc::clone(&has_symlink_dirs);
    let filter_dir_count = Arc::clone(&visited_dir_count);
    let filter_deadline_ticks = Arc::clone(&deadline_ticks);
    let filter_dirs_trunc = Arc::clone(&dirs_truncated_flag);
    let filter_timed_out = Arc::clone(&timed_out_flag);
    let filter_cancelled = Arc::clone(&cancelled_flag);
    let filter_cancel_token = cancel_token.clone();

    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        if filter_cancelled.load(Ordering::Relaxed)
            || filter_cancel_token
                .as_ref()
                .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            filter_cancelled.store(true, Ordering::Relaxed);
            return false;
        }
        if filter_deadline_ticks
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(32)
            && Instant::now() >= walk_deadline
        {
            filter_timed_out.store(true, Ordering::Relaxed);
            return false;
        }
        if filter_timed_out.load(Ordering::Relaxed) {
            return false;
        }
        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        for gi in filter_ancestor_ignores.iter() {
            match gi.matched_path_or_any_parents(entry.path(), is_dir) {
                ignore::Match::Ignore(_) => return false,
                ignore::Match::Whitelist(_) => break,
                ignore::Match::None => {}
            }
        }
        if !is_dir {
            return true;
        }

        let name = entry.file_name().to_string_lossy();
        if filter_include_ignored {
            if name == ".git" && !filter_unignored.contains(".git") {
                return false;
            }
        } else if DEFAULT_IGNORE_DIRS.contains(&name.as_ref())
            && !filter_unignored.contains(name.as_ref())
        {
            return false;
        }

        if !filter_exclude_filters.is_empty()
            && let Ok(rel) = entry.path().strip_prefix(&filter_search_root)
        {
            let rel_posix = to_posix_path(&rel.to_string_lossy());
            let clean_rel = rel_posix.trim_end_matches('/');
            if !clean_rel.is_empty() {
                let display_rel = filter_rel_prefix
                    .as_deref()
                    .map(|prefix| format!("{prefix}/{clean_rel}"));
                if filter_exclude_filters
                    .iter()
                    .any(|gf| gf.excludes_dir(clean_rel, display_rel.as_deref(), filter_files_only))
                {
                    return false;
                }
            }
        }

        // Only canonicalize symlinks for DAG dedup; inherit resolved symlink ancestor prefixes
        // when descending through a symlinked directory so child dedup keys stay canonical.
        let canon = if entry.path_is_symlink() {
            match std::fs::canonicalize(entry.path()) {
                Ok(p) => {
                    let resolved = strip_windows_verbatim(p);
                    let mut links = filter_symlink_dirs.lock();
                    links.push((entry.path().to_path_buf(), resolved.clone()));
                    filter_has_symlinks.store(true, Ordering::Relaxed);
                    resolved
                }
                Err(_) => return false,
            }
        } else {
            resolve_walk_canon_path(
                entry.path(),
                &filter_search_root,
                &filter_canon_root,
                &filter_has_symlinks,
                &filter_symlink_dirs,
            )
        };
        let inserted = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            canon.hash(&mut h);
            let shard_idx = (h.finish() as usize) & 15;
            let mut guard = filter_visited_shards[shard_idx].lock();
            guard.insert(canon)
        };
        if !inserted {
            return false;
        }

        let count = filter_dir_count.fetch_add(1, Ordering::Relaxed) + 1;
        if count > filter_max_dirs {
            filter_dirs_trunc.store(true, Ordering::Relaxed);
            return false;
        }
        true
    });

    if opts.max_files < 256 {
        let mut seen_canon_files: HashSet<PathBuf> = HashSet::new();
        let mut seen_errors: HashSet<String> = HashSet::new();

        for entry_res in builder.build() {
            if opts.budget.is_cancelled() {
                result.cancelled = true;
                result.truncated = true;
                break;
            }
            if Instant::now() >= walk_deadline {
                result.timed_out = true;
                result.truncated = true;
                break;
            }
            match entry_res {
                Ok(entry) => match classify_walk_entry(&entry, opts.search_root, opts.kind) {
                    None => continue,
                    Some(WalkEntry::Dir(clean_rel)) => {
                        if !file_filter(&clean_rel, true) {
                            continue;
                        }
                        if result.files.len() >= opts.max_files {
                            result.truncated = true;
                            break;
                        }
                        result.files.push(format!("{clean_rel}/"));
                    }
                    Some(WalkEntry::File(rel_posix)) => {
                        let canon_file = if entry.path_is_symlink() {
                            match std::fs::canonicalize(entry.path()) {
                                Ok(p) => strip_windows_verbatim(p),
                                Err(_) => continue,
                            }
                        } else {
                            resolve_walk_canon_path(
                                entry.path(),
                                opts.search_root,
                                &canon_root,
                                &has_symlink_dirs,
                                &symlink_dirs,
                            )
                        };
                        if !seen_canon_files.insert(canon_file) || !file_filter(&rel_posix, false) {
                            continue;
                        }
                        if result.files.len() >= opts.max_files {
                            result.truncated = true;
                            break;
                        }
                        result.files.push(rel_posix);
                    }
                },
                Err(err) => {
                    let mut classified = Vec::new();
                    collect_walk_errors(&err, opts.search_root, &mut classified);
                    for (is_dir, label) in classified {
                        record_walk_error(&mut result, &mut seen_errors, is_dir, label);
                    }
                }
            }
        }
    } else {
        let walk_threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        builder.threads(walk_threads);

        type WorkerBatch = (Vec<(String, Option<PathBuf>)>, Vec<(bool, String)>);
        let batches: Arc<Mutex<Vec<WorkerBatch>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_any_symlink = Arc::new(AtomicBool::new(false));
        let matched_count = Arc::new(AtomicUsize::new(0));
        let files_truncated = Arc::new(AtomicBool::new(false));
        let search_root_ref = opts.search_root;
        let kind = opts.kind;
        // Collect a generous headroom before early-quitting parallel workers so post-walk DFS sorting
        // yields the exact same deterministic prefix as single-threaded `sort_by_file_name`.
        let worker_cap = opts.max_files.saturating_mul(4).max(16_384);
        let filter_ref = &file_filter;
        let timed_out_ref = &timed_out_flag;
        let cancelled_ref = &cancelled_flag;
        let cancel_token_ref = &cancel_token;

        builder.build_parallel().run(|| {
            let batches = Arc::clone(&batches);
            let seen_sym = Arc::clone(&seen_any_symlink);
            let matched = Arc::clone(&matched_count);
            let trunc = Arc::clone(&files_truncated);
            let timed_out = Arc::clone(timed_out_ref);
            let cancelled = Arc::clone(cancelled_ref);
            let cancel_tok = cancel_token_ref.clone();
            let mut ticks: usize = 0;

            struct FlushOnDrop {
                items: Vec<(String, Option<PathBuf>)>,
                errors: Vec<(bool, String)>,
                batches: Arc<Mutex<Vec<WorkerBatch>>>,
            }
            impl Drop for FlushOnDrop {
                fn drop(&mut self) {
                    if !self.items.is_empty() || !self.errors.is_empty() {
                        let mut guard = self.batches.lock();
                        guard.push((
                            std::mem::take(&mut self.items),
                            std::mem::take(&mut self.errors),
                        ));
                    }
                }
            }
            let mut state = FlushOnDrop {
                items: Vec::new(),
                errors: Vec::new(),
                batches,
            };

            Box::new(move |entry_res| {
                ticks = ticks.wrapping_add(1);
                if cancelled.load(Ordering::Relaxed)
                    || cancel_tok
                        .as_ref()
                        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
                {
                    cancelled.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
                if (ticks & 63) == 0 && Instant::now() >= walk_deadline {
                    timed_out.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
                if trunc.load(Ordering::Relaxed) || timed_out.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                match entry_res {
                    Ok(entry) => match classify_walk_entry(&entry, search_root_ref, kind) {
                        None => return WalkState::Continue,
                        Some(WalkEntry::Dir(clean_rel)) => {
                            if !filter_ref(&clean_rel, true) {
                                return WalkState::Continue;
                            }
                            if matched.fetch_add(1, Ordering::Relaxed) >= worker_cap {
                                trunc.store(true, Ordering::Relaxed);
                                return WalkState::Quit;
                            }
                            state.items.push((format!("{clean_rel}/"), None));
                        }
                        Some(WalkEntry::File(rel_posix)) => {
                            let sym_canon = if entry.path_is_symlink() {
                                match std::fs::canonicalize(entry.path()) {
                                    Ok(p) => {
                                        seen_sym.store(true, Ordering::Relaxed);
                                        Some(strip_windows_verbatim(p))
                                    }
                                    Err(_) => return WalkState::Continue,
                                }
                            } else {
                                None
                            };
                            if !filter_ref(&rel_posix, false) {
                                return WalkState::Continue;
                            }
                            if matched.fetch_add(1, Ordering::Relaxed) >= worker_cap {
                                trunc.store(true, Ordering::Relaxed);
                                return WalkState::Quit;
                            }
                            state.items.push((rel_posix, sym_canon));
                        }
                    },
                    Err(err) => {
                        collect_walk_errors(&err, search_root_ref, &mut state.errors);
                    }
                }
                WalkState::Continue
            })
        });

        let mut all_items: Vec<(String, Option<PathBuf>)> = Vec::new();
        let mut seen_errors: HashSet<String> = HashSet::new();
        {
            let mut guard = batches.lock();
            let total_items: usize = guard.iter().map(|(items, _)| items.len()).sum();
            all_items.reserve(total_items);
            for (items, errs) in guard.drain(..) {
                all_items.extend(items);
                for (is_dir, label) in errs {
                    record_walk_error(&mut result, &mut seen_errors, is_dir, label);
                }
            }
        }

        all_items.sort_by(|a, b| cmp_dfs_posix(&a.0, &b.0));
        let need_symlink_dedup =
            seen_any_symlink.load(Ordering::Relaxed) || has_symlink_dirs.load(Ordering::Relaxed);
        if need_symlink_dedup {
            let mut seen_canon_files: HashSet<PathBuf> = HashSet::with_capacity(all_items.len());
            result.files.reserve(all_items.len().min(opts.max_files));
            for (rel_posix, sym_canon) in all_items {
                if rel_posix.ends_with('/') {
                    result.files.push(rel_posix);
                    continue;
                }
                let canon_file = sym_canon.unwrap_or_else(|| {
                    resolve_walk_canon_path(
                        &opts.search_root.join(&rel_posix),
                        opts.search_root,
                        &canon_root,
                        &has_symlink_dirs,
                        &symlink_dirs,
                    )
                });
                if seen_canon_files.insert(canon_file) {
                    result.files.push(rel_posix);
                }
            }
        } else {
            result.files = all_items.into_iter().map(|(rel, _)| rel).collect();
        }
        if result.files.len() > opts.max_files {
            result.files.truncate(opts.max_files);
            result.truncated = true;
        }
        if files_truncated.load(Ordering::Relaxed) {
            result.truncated = true;
        }
    }

    if cancelled_flag.load(Ordering::Relaxed) || opts.budget.is_cancelled() {
        result.cancelled = true;
        result.truncated = true;
    }
    if timed_out_flag.load(Ordering::Relaxed) {
        result.timed_out = true;
        result.truncated = true;
    }
    if dirs_truncated_flag.load(Ordering::Relaxed) {
        result.dirs_truncated = true;
        result.truncated = true;
    }
    result
}
