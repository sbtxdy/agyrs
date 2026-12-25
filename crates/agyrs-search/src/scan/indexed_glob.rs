//! Indexed repository eligibility, sub-prefix alignment, and in-memory `glob` execution.

use super::glob::{GlobFinalizeParams, finalize_glob_walk_output, glob_scan_limit};
use super::glob_filter::{
    ParsedGlobFilter, parse_glob_filter, parse_glob_filter_for_kind, resolve_unignored_dirs,
};
use super::matcher::FileTypeMatcher;
use super::walk::{WalkResult, explicit_path_penetrates_ignored, is_plain_real_dir};
use crate::parse::types::{
    GlobKind, OutputMode, QueryBudget, SearchQuery, SearchQueryType, SortBy,
    relative_prefix_with_index,
};
use agyrs_core::encoding::RequestedEncoding;
use agyrs_core::paths::{
    canonicalize_best_effort, default_ignored_dir, find_git_root, normalize_lexical,
    rel_posix_under, strip_windows_verbatim, to_windows_io_path,
};
use agyrs_core::workspace::{RepoHandle, RepoState, WorkspaceEngine, cmp_dfs_posix};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// Computes the repo-relative POSIX prefix of `search_root` inside `repo_root` (`""` if identical).
/// Returns `None` if `search_root` lies outside `repo_root` or traverses any hidden (`.foo`) or
/// `DEFAULT_IGNORE_DIRS` segment excluded from `WorkspaceEngine`'s catalog.
pub(crate) fn eligible_repo_sub_prefix(
    repo_root: &Path,
    search_root: &Path,
    base_cwd: &Path,
) -> Option<String> {
    // Keep the requested spelling until the synced catalog checks for links.
    // Canonicalizing an in-repo junction would apply the target's ignore rules.
    let lexical = normalize_lexical(&strip_windows_verbatim(search_root.to_path_buf()));
    let sub_prefix = rel_posix_under(repo_root, &lexical).or_else(|| {
        // The workspace itself can be reached through an external junction (`alias` or `alias/pkg`).
        // Verify that `base_cwd` only descends through real directories below an alias of
        // `repo_root`, preserving every lexical segment below `base_cwd` for link checks.
        let base_lex = normalize_lexical(&strip_windows_verbatim(base_cwd.to_path_buf()));
        let relative = rel_posix_under(&base_lex, &lexical)?;
        let real =
            strip_windows_verbatim(std::fs::canonicalize(to_windows_io_path(&base_lex)).ok()?);
        let base_rel = rel_posix_under(repo_root, &real)?;
        let base_clean = base_rel.trim_matches('/');
        if base_clean.is_empty() {
            return Some(relative);
        }
        let mut cursor = base_lex.as_path();
        for _ in base_clean.split('/') {
            if !is_plain_real_dir(cursor) {
                return None;
            }
            cursor = cursor.parent()?;
        }
        let alias_real =
            strip_windows_verbatim(std::fs::canonicalize(to_windows_io_path(cursor)).ok()?);
        if rel_posix_under(repo_root, &alias_real).as_deref() != Some("") {
            return None;
        }
        let rel_clean = relative.trim_matches('/');
        if rel_clean.is_empty() {
            Some(base_clean.to_string())
        } else {
            Some(format!("{base_clean}/{rel_clean}"))
        }
    })?;
    let clean = sub_prefix.trim_matches('/');
    if clean
        .split('/')
        .filter(|seg| !seg.is_empty())
        .any(|seg| seg.starts_with('.') || default_ignored_dir(seg))
    {
        return None;
    }
    Some(clean.to_string())
}

pub(crate) fn eligible_repo_sub_prefix_fast(repo: &RepoHandle, prefix: &str) -> Option<String> {
    align_indexed_sub_prefix(&repo.read_state(), prefix)
}

fn filter_requires_cold_scan(filter: Option<&ParsedGlobFilter>) -> bool {
    filter.is_some_and(|gf| gf.targets_hidden)
        || !resolve_unignored_dirs(false, &[filter]).is_empty()
}

/// Fast CPU-only preflight check deciding whether a directory query is guaranteed to bypass
/// `WorkspaceEngine` and fall back to the cold disk scanner, so batches that only contain
/// cold-bound queries avoid constructing an unused repository index.
pub(crate) fn query_requires_cold_scan(query: &SearchQuery) -> bool {
    if query.include_ignored {
        return true;
    }
    match query.query_type {
        SearchQueryType::Git | SearchQueryType::Ast => true,
        SearchQueryType::Text
        | SearchQueryType::Regex
        | SearchQueryType::Fuzzy
        | SearchQueryType::Symbol => {
            if query.query_type != SearchQueryType::Fuzzy
                && !matches!(
                    query.encoding,
                    RequestedEncoding::Auto | RequestedEncoding::Utf8
                )
            {
                return true;
            }
            match parse_glob_filter(query.glob.as_deref(), false) {
                Ok(glob_filter) => filter_requires_cold_scan(glob_filter.as_ref()),
                Err(_) => true,
            }
        }
        SearchQueryType::Glob => {
            let trimmed = query.pattern.trim();
            let pattern = if trimmed.is_empty() { "**/*" } else { trimmed };
            let Ok(pattern_filter) =
                parse_glob_filter_for_kind(Some(pattern), query.case_sensitive, query.kind)
            else {
                return true;
            };
            let Ok(extra_filter) =
                parse_glob_filter_for_kind(query.glob.as_deref(), query.case_sensitive, query.kind)
            else {
                return true;
            };
            filter_requires_cold_scan(pattern_filter.as_ref())
                || filter_requires_cold_scan(extra_filter.as_ref())
        }
    }
}

/// Checks whether a directory query can be served from `WorkspaceEngine` without changing semantics,
/// returning the validated repo-relative POSIX prefix (`""` for repo root) when eligible.
pub(super) fn can_use_repo_index(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    repo_root: &Path,
    filters: &[Option<&ParsedGlobFilter>],
) -> Option<String> {
    if query.include_ignored {
        return None;
    }
    if filters
        .iter()
        .any(|f| f.is_some_and(|gf| gf.targets_hidden))
    {
        return None;
    }
    if !resolve_unignored_dirs(false, filters).is_empty() {
        return None;
    }
    if query.path.is_some() && explicit_path_penetrates_ignored(search_root, base_cwd) {
        return None;
    }
    eligible_repo_sub_prefix(repo_root, search_root, base_cwd)
}

fn can_use_pre_resolved_index(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    filters: &[Option<&ParsedGlobFilter>],
) -> bool {
    if query.include_ignored {
        return false;
    }
    if filters
        .iter()
        .any(|f| f.is_some_and(|gf| gf.targets_hidden))
    {
        return false;
    }
    if !resolve_unignored_dirs(false, filters).is_empty() {
        return false;
    }
    if query.path.is_some() && explicit_path_penetrates_ignored(search_root, base_cwd) {
        return false;
    }
    true
}

/// For non-Git workspaces when `search_root` is a strict subdirectory inside `base_cwd`,
/// roots `WorkspaceEngine` at `base_cwd` so root-level ignore files (`.ignore`, `.gitignore`,
/// `.antigravityignore`) are loaded consistently with `walk.rs`.
pub(crate) fn effective_repo_seed<'a>(search_root: &'a Path, base_cwd: &'a Path) -> &'a Path {
    if search_root != base_cwd
        && find_git_root(search_root).is_none()
        && let Some(rel) = rel_posix_under(
            &canonicalize_best_effort(base_cwd),
            &canonicalize_best_effort(search_root),
        )
        && !rel.is_empty()
    {
        base_cwd
    } else {
        search_root
    }
}

pub(super) fn resolve_indexed_repo(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    filters: &[Option<&ParsedGlobFilter>],
    engine: &WorkspaceEngine,
    pre_resolved: Option<(&Arc<RepoHandle>, Option<&str>)>,
    want_content: bool,
) -> Option<(Arc<RepoHandle>, String)> {
    let (pre_synced_repo, pre_sub_prefix) = match pre_resolved {
        Some((r, sub)) => (Some(r), sub),
        None => (None, None),
    };
    if let (Some(repo), Some(sub)) = (pre_synced_repo, pre_sub_prefix) {
        if !can_use_pre_resolved_index(query, search_root, base_cwd, filters) {
            return None;
        }
        return Some((Arc::clone(repo), sub.to_string()));
    }
    let repo_seed = effective_repo_seed(search_root, base_cwd);
    let tracked_root = match pre_synced_repo {
        Some(r) => r.root().to_path_buf(),
        None => engine.resolve_tracked_root(repo_seed),
    };
    let sub_prefix = can_use_repo_index(query, search_root, base_cwd, &tracked_root, filters)?;
    let repo = match pre_synced_repo {
        Some(r) => Arc::clone(r),
        None => {
            let r = engine.get_or_create_repo(repo_seed);
            r.sync_if_needed(want_content);
            r
        }
    };
    let sub_prefix = if repo.root() == tracked_root.as_path() {
        sub_prefix
    } else {
        eligible_repo_sub_prefix(repo.root(), search_root, base_cwd)?
    };
    Some((repo, sub_prefix))
}

/// Align to the catalog's spelling and reject only scopes affected by a link.
/// Ignored directories are absent from the catalog and require a disk walk.
pub(super) fn align_indexed_sub_prefix(state: &RepoState, sub_prefix: &str) -> Option<String> {
    if !state.initialized || state.catalog_truncated || state.has_symlinks_in_scope(sub_prefix) {
        return None;
    }
    if sub_prefix.is_empty() {
        return Some(String::new());
    }
    if let Some(index) = state.lookup_dir_idx(sub_prefix) {
        return Some(state.dirs[index].rel_posix.clone());
    }
    // This scope can be missing because its parent's rules could not be read.
    // Falling through to a fresh walker would drop that evidence.
    state
        .has_blocked_rules_in_scope(sub_prefix)
        .then(|| sub_prefix.to_owned())
}

#[test]
fn junction_requires_disk_only_in_the_affected_subtree() {
    use crate::tests::TempWorkspace;
    let workspace = TempWorkspace::new("scoped-junction");
    let outside = TempWorkspace::new("scoped-junction-target");
    workspace.write_file("src/lib.rs", "fn local() {}");
    workspace.write_file("src-old/keep.rs", "fn other() {}");
    outside.write_file("child/file.rs", "fn remote() {}");
    let status = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(workspace.root.join("src-old").join("link"))
        .arg(&outside.root)
        .status()
        .expect("create directory junction");
    assert!(status.success());
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&workspace.root);
    repo.sync_if_needed(false);
    let state = repo.read_state();
    assert_eq!(
        align_indexed_sub_prefix(&state, "SRC").as_deref(),
        Some("src")
    );
    for prefix in ["", "src-old", "SRC-OLD/link", "src-old/link/child"] {
        assert!(state.has_symlinks_in_scope(prefix), "{prefix}");
        assert!(align_indexed_sub_prefix(&state, prefix).is_none());
    }
}

#[tokio::test]
async fn in_repo_junction_search_uses_lexical_ignore_rules_cold_and_warm() {
    check_junction_search_ignore_rules(false).await;
}

#[tokio::test]
async fn in_repo_junction_search_respects_git_root_ignore_rules_cold_and_warm() {
    check_junction_search_ignore_rules(true).await;
}

#[cfg(test)]
fn make_junction(root: &Path, name: &str) {
    let status = std::process::Command::new("cmd.exe")
        .current_dir(root)
        .args(["/d", "/c", "mklink", "/J", name, "real"])
        .status()
        .expect("create internal junction");
    assert!(status.success());
}

#[cfg(test)]
async fn check_junction_search_ignore_rules(in_git_repo: bool) {
    use crate::tests::TempWorkspace;
    use agyrs_core::{NoopAstAnalyzer, ToolRuntimeConfig};
    use serde_json::json;
    use std::sync::OnceLock;

    let ws = TempWorkspace::new("junction-ignore");
    if in_git_repo {
        std::fs::create_dir(ws.root.join(".git")).expect("create .git marker");
    }
    // The same files have opposite visibility through the junction and its target.
    ws.write_file(".ignore", "/alias/skip.rs\n/real/keep.rs\n");
    ws.write_file("real/skip.rs", "fn alias_hidden() {}\n");
    ws.write_file("real/keep.rs", "fn alias_visible() {}\n");
    make_junction(&ws.root, "alias");
    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let query = json!({"queries": [{"type":"text", "path":"alias", "pattern":"alias_"}]});
    for config in [
        ToolRuntimeConfig::default(),
        ToolRuntimeConfig::default().with_workspace_engine(Some(engine)),
    ] {
        let out =
            crate::run_batch_search(query.clone(), &ws.root, config, Arc::new(NoopAstAnalyzer))
                .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("alias_visible"), "{}", out.text);
        assert!(!out.text.contains("alias_hidden"), "{}", out.text);

        // Check the Git index and explicit bypass against the same target.
        if !in_git_repo {
            continue;
        }
        let files = crate::run_batch_search(
            json!({"queries": [
                {"type":"glob", "path":"real", "pattern":"*.rs"},
                {"type":"glob", "path":"alias", "pattern":"*.rs", "include_ignored":true}
            ]}),
            &ws.root,
            config,
            Arc::new(NoopAstAnalyzer),
        )
        .await;
        assert!(!files.is_error, "{}", files.text);
        assert!(files.text.contains("real/skip.rs"), "{}", files.text);
        assert!(!files.text.contains("real/keep.rs"), "{}", files.text);
        assert!(files.text.contains("alias/keep.rs"), "{}", files.text);
        assert!(files.text.contains("alias/skip.rs"), "{}", files.text);
    }
}

#[tokio::test]
async fn git_junction_search_preserves_rule_precedence_below_the_link() {
    use crate::tests::TempWorkspace;
    use agyrs_core::{NoopAstAnalyzer, ToolRuntimeConfig};
    use serde_json::json;

    let ws = TempWorkspace::new("junction-descendant");
    ws.write_file(".git/info/exclude", "/Ülink/pkg/excluded.rs\n");
    ws.write_file(".ignore", "/Ülink/pkg/blocked.rs\n/Ülink/pkg/restored.rs\n");
    ws.write_file("real/pkg/.ignore", "!restored.rs\n");
    ws.write_file("real/pkg/.gitignore", "!blocked.rs\n");
    for name in ["excluded", "blocked", "restored"] {
        ws.write_file(&format!("real/pkg/{name}.rs"), "fn marker() {}\n");
    }
    make_junction(&ws.root, "Ülink");

    // A closer .ignore can restore a file, but a lower-priority .gitignore cannot.
    for (cwd, path) in [("", "Ülink/pkg"), ("", "üLINK/PKG"), ("Ülink", "pkg")] {
        let out = crate::run_batch_search(
            json!({"queries":[{"type":"glob","path":path,"pattern":"*.rs"}]}),
            &ws.root.join(cwd),
            ToolRuntimeConfig::default(),
            Arc::new(NoopAstAnalyzer),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("restored.rs"), "{}", out.text);
        assert!(!out.text.contains("blocked.rs"), "{}", out.text);
        assert!(!out.text.contains("excluded.rs"), "{}", out.text);
    }
}

#[tokio::test]
async fn git_junction_search_inside_ignored_cwd_honors_local_rules() {
    use crate::tests::TempWorkspace;
    use agyrs_core::{NoopAstAnalyzer, ToolRuntimeConfig};
    use serde_json::json;

    let ws = TempWorkspace::new("junction-ignored-cwd");
    ws.write_file(".git/info/exclude", "");
    ws.write_file(".gitignore", "/ignored/\n");
    ws.write_file("ignored/project/.ignore", "/alias/skip.rs\n");
    ws.write_file("ignored/project/.gitignore", "/alias/local.rs\n");
    ws.write_file("ignored/project/real/local.rs", "fn git_hidden() {}\n");
    ws.write_file("ignored/project/real/skip.rs", "fn hidden() {}\n");
    ws.write_file("ignored/project/real/keep.rs", "fn visible() {}\n");
    let cwd = ws.root.join("ignored").join("project");
    make_junction(&cwd, "alias");
    let out = crate::run_batch_search(
        json!({"queries":[{"type":"text","path":"alias","pattern":"fn "}]}),
        &cwd,
        ToolRuntimeConfig::default(),
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("visible()"), "{}", out.text);
    assert!(!out.text.contains("hidden()"), "{}", out.text);
}

#[tokio::test]
async fn git_junction_search_explicitly_enters_excluded_link_without_target_rules() {
    use crate::tests::TempWorkspace;
    use agyrs_core::{NoopAstAnalyzer, ToolRuntimeConfig};
    use serde_json::json;

    let ws = TempWorkspace::new("junction-excluded-link");
    ws.write_file(".git/info/exclude", "/alias/\n");
    ws.write_file(".ignore", "/real/keep.rs\n");
    ws.write_file("real/.ignore", "/skip.rs\n");
    ws.write_file("real/keep.rs", "fn keep() {}\n");
    ws.write_file("real/skip.rs", "fn skip() {}\n");
    make_junction(&ws.root, "alias");
    let out = crate::run_batch_search(
        json!({"queries":[{"type":"glob","path":"alias","pattern":"*.rs"}]}),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("alias/keep.rs"), "{}", out.text);
    assert!(!out.text.contains("skip.rs"), "{}", out.text);
}

/// Strips `sub_prefix` from a repo-relative POSIX path, returning `None` if outside `search_root`.
#[inline]
pub(super) fn strip_sub_prefix<'a>(rel_posix: &'a str, sub_prefix: &str) -> Option<&'a str> {
    if sub_prefix.is_empty() {
        Some(rel_posix)
    } else {
        rel_posix
            .strip_prefix(sub_prefix)
            .and_then(|rest| rest.strip_prefix('/'))
    }
}

#[inline]
pub(super) fn within_max_depth(rel_from_search: &str, max_depth: Option<usize>) -> bool {
    let Some(max_d) = max_depth else {
        return true;
    };
    let trimmed = rel_from_search.trim_end_matches('/');
    let depth = trimmed.bytes().filter(|&b| b == b'/').count() + 1;
    depth <= max_d
}

pub(super) fn has_blind_spot_scope_mismatch(
    state: &agyrs_core::workspace::RepoState,
    sub_prefix: &str,
    query: &SearchQuery,
    filters: &[Option<&ParsedGlobFilter>],
) -> bool {
    (state.unreachable_dirs > 0 || state.skipped_errors > 0)
        && !state.has_blocked_rules_in_scope(sub_prefix)
        && (!sub_prefix.is_empty()
            || query.max_depth.is_some()
            || filters.iter().flatten().any(|f| !f.negatives.is_empty()))
}

/// Attempts to execute a directory `type: "glob"` query entirely from the live in-memory catalog.
pub(crate) fn try_run_indexed_glob(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    budget: &QueryBudget,
    engine: &WorkspaceEngine,
    pre_synced_repo: Option<&Arc<RepoHandle>>,
    pre_sub_prefix: Option<&str>,
) -> Option<Result<crate::parse::types::SearchBody, String>> {
    if budget.is_cancelled() {
        return Some(Err("Search cancelled.".to_string()));
    }
    let trimmed_pattern = query.pattern.trim();
    let pattern = if trimmed_pattern.is_empty() {
        "**/*"
    } else {
        trimmed_pattern
    };
    let type_matcher = match FileTypeMatcher::build(query.file_type.as_deref()) {
        Ok(m) => m,
        Err(e) => return Some(Err(e)),
    };
    let pattern_filter =
        match parse_glob_filter_for_kind(Some(pattern), query.case_sensitive, query.kind) {
            Ok(Some(f)) => f,
            Ok(None) => return Some(Err(format!("Invalid glob pattern '{pattern}'"))),
            Err(e) => return Some(Err(e)),
        };
    let extra_glob_filter =
        match parse_glob_filter_for_kind(query.glob.as_deref(), query.case_sensitive, query.kind) {
            Ok(f) => f,
            Err(e) => return Some(Err(e)),
        };

    let (repo, sub_prefix) = resolve_indexed_repo(
        query,
        search_root,
        base_cwd,
        &[Some(&pattern_filter), extra_glob_filter.as_ref()],
        engine,
        pre_synced_repo.map(|r| (r, pre_sub_prefix)),
        false,
    )?;
    let state = repo.read_state();
    let sub_prefix = align_indexed_sub_prefix(&state, &sub_prefix)?;
    if has_blind_spot_scope_mismatch(
        &state,
        &sub_prefix,
        query,
        &[Some(&pattern_filter), extra_glob_filter.as_ref()],
    ) {
        return None;
    }

    let rel_prefix = relative_prefix_with_index(base_cwd, search_root, Some(&sub_prefix))
        .filter(|prefix| !prefix.is_empty());
    let scan_limit = glob_scan_limit(query);
    let track_mtimes = query.sort_by == SortBy::Mtime;
    // The warm catalog already holds every file's `mtime_ns` in RAM, so `sort_by: "mtime"`
    // inspects all matching entries rather than pre-truncating at 2,000 in DFS/lexical order.
    let unbounded_mtime_scan = track_mtimes
        && matches!(
            query.output_mode,
            OutputMode::Content | OutputMode::FilesWithMatches
        );

    let matches_entry = |rel_from_search: &str, is_dir: bool| -> bool {
        if !within_max_depth(rel_from_search, query.max_depth) {
            return false;
        }
        let display_rel = rel_prefix
            .as_deref()
            .map(|prefix| format!("{prefix}/{rel_from_search}"));
        let test_path = display_rel.as_deref().unwrap_or(rel_from_search);
        (is_dir || (type_matcher.matches(rel_from_search) && query.includes_test_path(test_path)))
            && pattern_filter.matches_paths(rel_from_search, display_rel.as_deref(), is_dir)
            && extra_glob_filter.as_ref().is_none_or(|extra| {
                extra.matches_paths(rel_from_search, display_rel.as_deref(), is_dir)
            })
    };

    let mut matched: Vec<String> = Vec::new();
    let mut pre_mtimes: Option<HashMap<String, i128>> = track_mtimes.then(HashMap::new);
    let mut truncated = false;
    let include_files = matches!(query.kind, GlobKind::File | GlobKind::All);
    let include_dirs = matches!(query.kind, GlobKind::Directory | GlobKind::All);
    let mut fi = if include_files { 0 } else { state.files.len() };
    let mut di = if include_dirs { 0 } else { state.dirs.len() };

    // Two-pointer DFS merge keeps directories interleaved with files (matching `WalkBuilder`)
    // so `kind: "all"` never skips alphabetically earlier directories when files reach `scan_limit`.
    while fi < state.files.len() || di < state.dirs.len() {
        if ((fi + di) & 255) == 0 && budget.is_cancelled() {
            return Some(Err("Search cancelled.".to_string()));
        }
        let take_dir = match (state.files.get(fi), state.dirs.get(di)) {
            (Some(f), Some(d)) => {
                cmp_dfs_posix(&d.rel_posix, &f.rel_posix) != std::cmp::Ordering::Greater
            }
            (None, Some(_)) => true,
            (Some(_), None) => false,
            (None, None) => break,
        };
        let (raw_rel, is_dir, mtime_ns) = if take_dir {
            let d = &state.dirs[di];
            di += 1;
            (d.rel_posix.as_str(), true, d.mtime_ns)
        } else {
            let f = &state.files[fi];
            fi += 1;
            (f.rel_posix.as_str(), false, f.fingerprint.mtime_ns)
        };
        let Some(rel_sub) = strip_sub_prefix(raw_rel, &sub_prefix) else {
            continue;
        };
        if matches_entry(rel_sub, is_dir) {
            if !unbounded_mtime_scan && matched.len() >= scan_limit {
                truncated = true;
                break;
            }
            let entry_str = if is_dir {
                format!("{rel_sub}/")
            } else {
                rel_sub.to_string()
            };
            if let Some(ref mut map) = pre_mtimes {
                map.insert(entry_str.clone(), mtime_ns);
            }
            matched.push(entry_str);
        }
    }

    let unreachable_dirs = state.unreachable_dirs;
    let unreachable_dir_samples = state.unreachable_dir_samples.clone();
    let skipped_errors = state.skipped_errors;
    let skipped_samples = state.skipped_samples.clone();
    drop(state);

    let walked = WalkResult {
        files: matched,
        truncated,
        timed_out: false,
        cancelled: false,
        dirs_truncated: false,
        unreachable_dirs,
        unreachable_dir_samples,
        skipped_errors,
        skipped_samples,
    };

    Some(Ok(finalize_glob_walk_output(
        &walked,
        &GlobFinalizeParams {
            query,
            pattern,
            pattern_filter: &pattern_filter,
            extra_glob_filter: extra_glob_filter.as_ref(),
            search_root,
            base_cwd,
            rel_prefix: rel_prefix.as_deref(),
            budget,
            pre_mtimes: pre_mtimes.as_ref(),
        },
    )))
}
