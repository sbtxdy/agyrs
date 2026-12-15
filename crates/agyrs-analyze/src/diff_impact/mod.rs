//! `diff_impact`: AST-level Git diff summary + signature-change blast radius analysis.

#[cfg(test)]
mod caller_classification_tests;
mod caller_locals;
mod caller_targets;
pub(crate) mod callers;
pub(crate) mod callers_ctor;
pub(crate) mod callers_filter;
mod callers_git;
pub(crate) mod diff_parse;
pub(crate) mod format;
pub(crate) mod git;
mod odb;
pub use odb::evidence::{WorktreeEvidence, capture_worktree_evidence};
pub(crate) mod signature;
pub(crate) mod symbols;

use crate::workspace_io::{
    Report, compute_analyze_budget, compute_checks_budget, reject_unknown_keys,
    resolve_canonical_paths, validate_checked_cwd, validate_request_paths,
};
use agyrs_core::args::{
    PathListOptions, parse_path_list, parse_strict_optional_bool, parse_strict_optional_usize,
    with_validation_example,
};
use agyrs_core::budget::slice_utf8_bytes;
use agyrs_core::lang::is_lockfile_path;
use agyrs_core::paths::{infer_common_existing_dir, is_full_abs_path, rel_posix_under};
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use caller_targets::collect_caller_targets;
use callers::{CallerSource, scan_callers};
use diff_parse::{FileDiffStatus, LineRange, ParsedFileDiff, parse_unified_diff};
use format::{DiffImpactRenderInput, format_diff_impact_output, format_no_diff_output};
use git::{
    BaseRefSpec, ContentSource, GIT_DIFF_TIMEOUT_MS, MAX_DIFF_OUTPUT_BYTES, UntrackedScanResult,
    build_diff_pathspec_args, format_git_failure, git_has_head, git_merge_base, git_ok,
    list_untracked_files, remaining_timeout_ms, resolve_repo_root, run_git,
    unborn_staged_hint_if_needed, validate_base_and_staged_spec,
};
use odb::{BlobFetchRequest, WorktreeBatchLoad, batch_load_git_blobs, batch_load_worktree_files};
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use symbols::{FileImpactSummary, FileVersionPair, analyze_file_symbols};

pub const EXAMPLE_DIFF_IMPACT: &str =
    r#"{"cwd":"C:\\path\\to\\repo","base":"HEAD~1","with_callers":true}"#;
pub const MAX_DIFF_IMPACT_PATHS: usize = 40;
pub const MIN_CALLERS_PER_SYMBOL: usize = 1;
pub const MAX_CALLERS_PER_SYMBOL: usize = 30;
pub const DEFAULT_CALLERS_PER_SYMBOL: usize = 8;

const MAX_AST_FILES: usize = 200;
const FALLBACK_ADVICE: &str =
    "fall back to `batch_search` git diff queries and `quick_outline` on changed files.";

async fn resolve_target_repo_root(
    validated_cwd: &Path,
    raw_paths: &[String],
    deadline: Instant,
) -> Result<PathBuf, String> {
    let all_abs = !raw_paths.is_empty() && raw_paths.iter().all(|p| is_full_abs_path(p));
    let abs_targets = if all_abs {
        resolve_canonical_paths(raw_paths, validated_cwd)?
    } else {
        Vec::new()
    };
    let inferred = all_abs
        .then(|| infer_common_existing_dir(&abs_targets, None))
        .flatten();
    let has_external = abs_targets
        .iter()
        .any(|t| rel_posix_under(validated_cwd, t).is_none());

    if has_external
        && let Some(ref dir) = inferred
        && let Ok(root) = resolve_repo_root(dir, deadline).await
    {
        return Ok(root);
    }

    match resolve_repo_root(validated_cwd, deadline).await {
        Ok(root) => Ok(root),
        Err(cwd_err) => {
            let fallback_dir = inferred
                .as_deref()
                .filter(|d| *d != validated_cwd)
                .or_else(|| {
                    has_external
                        .then(|| {
                            abs_targets.first().map(|t| {
                                if t.is_dir() {
                                    t.as_path()
                                } else {
                                    t.parent().unwrap_or(t.as_path())
                                }
                            })
                        })
                        .flatten()
                });
            if let Some(dir) = fallback_dir
                && let Ok(root) = resolve_repo_root(dir, deadline).await
            {
                return Ok(root);
            }
            Err(cwd_err)
        }
    }
}

fn skipped_pair(
    diff: ParsedFileDiff,
    ast_supported: bool,
    skipped_reason: Option<String>,
) -> FileVersionPair {
    FileVersionPair {
        diff,
        old_text: None,
        new_text: None,
        ast_supported,
        is_untracked: false,
        skipped_reason,
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiffImpactRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub staged: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    pub with_callers: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub with_tests: bool,
    pub max_callers_per_symbol: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
}

impl Default for DiffImpactRequest {
    fn default() -> Self {
        Self {
            base: None,
            staged: false,
            paths: Vec::new(),
            with_callers: true,
            with_tests: false,
            max_callers_per_symbol: DEFAULT_CALLERS_PER_SYMBOL,
            max_chars: None,
        }
    }
}

fn validate_base_and_staged(
    base: Option<&str>,
    staged: bool,
) -> Result<Option<BaseRefSpec>, ToolOutput> {
    validate_base_and_staged_spec(base, staged).map_err(ToolOutput::err)
}

pub fn parse_diff_impact_from_json(args: &Value) -> Result<DiffImpactRequest, ToolOutput> {
    let empty = serde_json::Map::new();
    let obj = match args {
        Value::Object(map) => map,
        Value::Null => &empty,
        _ => {
            return Err(ToolOutput::err(with_validation_example(
                "Error: 'diff_impact' arguments must be a JSON object.",
                EXAMPLE_DIFF_IMPACT,
            )));
        }
    };

    const TOP_LEVEL_KEYS: &[&str] = &[
        "cwd",
        "base",
        "staged",
        "paths",
        "with_callers",
        "with_tests",
        "max_callers_per_symbol",
        "max_chars",
    ];
    reject_unknown_keys(obj, TOP_LEVEL_KEYS, "diff_impact")?;

    let staged = parse_strict_optional_bool(obj.get("staged"), "staged")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    let with_callers = parse_strict_optional_bool(obj.get("with_callers"), "with_callers")
        .map_err(ToolOutput::err)?
        .unwrap_or(true);
    let with_tests = parse_strict_optional_bool(obj.get("with_tests"), "with_tests")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    let max_callers_per_symbol =
        parse_strict_optional_usize(obj.get("max_callers_per_symbol"), "max_callers_per_symbol")
            .map_err(ToolOutput::err)?
            .unwrap_or(DEFAULT_CALLERS_PER_SYMBOL);
    let max_chars =
        parse_strict_optional_usize(obj.get("max_chars"), "max_chars").map_err(ToolOutput::err)?;

    let base = match obj.get("base") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => (!s.trim().is_empty()).then(|| s.clone()),
        Some(_) => {
            return Err(ToolOutput::err(with_validation_example(
                "Error: 'base' must be a git ref or range string.",
                EXAMPLE_DIFF_IMPACT,
            )));
        }
    };

    let paths: Vec<String> = match obj.get("paths") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => {
            let opts = PathListOptions {
                tool_name: "diff_impact",
                example_json: EXAMPLE_DIFF_IMPACT,
                fallback_advice: FALLBACK_ADVICE,
                max_items: MAX_DIFF_IMPACT_PATHS,
                item_label: "path string",
            };
            parse_path_list(raw, &opts).map_err(ToolOutput::err)?
        }
    };

    Ok(DiffImpactRequest {
        base,
        staged,
        paths,
        with_callers,
        with_tests,
        max_callers_per_symbol,
        max_chars,
    })
}

pub async fn run_diff_impact_request(
    request: DiffImpactRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    run_diff_analysis(request, base_cwd, config, ast_analyzer, false, false).await
}

pub(crate) async fn run_diff_analysis(
    request: DiffImpactRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
    checks_only: bool,
    history_impact: bool,
) -> ToolOutput {
    let base_spec = match validate_base_and_staged(request.base.as_deref(), request.staged) {
        Ok(spec) => spec,
        Err(err) => return err,
    };
    let history_ref = history_impact.then(|| match &base_spec {
        Some(BaseRefSpec::TwoDot { right, .. } | BaseRefSpec::ThreeDot { right, .. }) => {
            right.clone()
        }
        _ => "HEAD".to_owned(),
    });
    let raw_paths = match validate_request_paths(
        &request.paths,
        MAX_DIFF_IMPACT_PATHS,
        EXAMPLE_DIFF_IMPACT,
        false,
    ) {
        Ok(paths) => paths,
        Err(err) => return err,
    };

    let staged = request.staged;
    let with_callers = request.with_callers;
    let max_callers_per_symbol = request
        .max_callers_per_symbol
        .clamp(MIN_CALLERS_PER_SYMBOL, MAX_CALLERS_PER_SYMBOL);

    let (budget, deadline) = if request.with_tests || checks_only {
        compute_checks_budget(&config, request.max_chars)
    } else {
        compute_analyze_budget(&config, request.max_chars)
    };
    let (max_chars, max_bytes) = (budget.chars, budget.bytes);

    let validated_cwd = match validate_checked_cwd(base_cwd) {
        Ok(dir) => dir,
        Err(err) => return err,
    };

    let repo_root = match resolve_target_repo_root(&validated_cwd, &raw_paths, deadline).await {
        Ok(root) => root,
        Err(err) => return ToolOutput::err(err),
    };

    let resolved_paths = match resolve_canonical_paths(&raw_paths, &validated_cwd) {
        Ok(paths) => paths,
        Err(err) => return ToolOutput::err(err),
    };
    let mut repo_paths: Vec<String> = Vec::with_capacity(raw_paths.len());
    for (raw, abs) in raw_paths.iter().zip(resolved_paths) {
        let Some(rel) = rel_posix_under(&repo_root, &abs) else {
            return ToolOutput::err(format!(
                "Error: path '{raw}' is outside the git repository root ({}). Pass 'cwd' pointing to the target repository root.",
                repo_root.display()
            ));
        };
        repo_paths.push(if rel.is_empty() { ".".to_string() } else { rel });
    }

    // Verified diff_impact result cache (only when OS file watcher is live + Git HEAD/refs/index verified).
    let extra_refs: Vec<&str> = match base_spec.as_ref() {
        Some(BaseRefSpec::Single(r)) => vec![r.as_str()],
        Some(
            BaseRefSpec::TwoDot { left, right, .. } | BaseRefSpec::ThreeDot { left, right, .. },
        ) => {
            vec![left.as_str(), right.as_str()]
        }
        Some(BaseRefSpec::ThreeDotWorktree { left, .. }) => vec![left.as_str()],
        None => Vec::new(),
    };
    let workspace_engine = config.workspace_engine;
    let mut synced_repo: Option<Arc<agyrs_core::workspace::RepoHandle>> = None;
    let diff_cache_key: Option<String> = if let Some(engine) = workspace_engine {
        let repo = engine.get_or_create_repo(&repo_root);
        if repo.root() == repo_root {
            let repo_for_sync = Arc::clone(&repo);
            let _ = spawn_rayon(move || repo_for_sync.sync_if_needed(false)).await;
            synced_repo = Some(Arc::clone(&repo));
            let state = repo.read_state();
            if state.initialized
                && state.watcher_active
                && !state.has_symlinks
                && !state.catalog_truncated
                && let Some(git_fp) = odb::try_git_state_fingerprint(&repo_root, &extra_refs)
            {
                let key = format!(
                    "root={}|git={}|gmeta={}|cgen={}|wgen={}|base={:?}|staged={}|paths={:?}|callers={}|tests={}|only_checks={}|maxc={}|mc={}|mb={}",
                    repo_root.display(),
                    git_fp,
                    state.git_meta_generation,
                    state.content_generation,
                    state.worktree_event_generation,
                    request.base,
                    staged,
                    repo_paths,
                    with_callers,
                    request.with_tests,
                    checks_only,
                    max_callers_per_symbol,
                    max_chars,
                    max_bytes,
                );
                Some(key)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    #[cfg(test)]
    let observed_key = post_sync_test_hook::run(&repo_root);

    let mut diff_args: Vec<String> = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--unified=0",
        "--no-color",
        "--find-renames",
        "--full-index",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    if let Some(BaseRefSpec::Single(ref_name)) = &base_spec
        && ref_name == "HEAD"
        && !git_has_head(&repo_root, deadline).await
    {
        return ToolOutput::err(
            "Error: repository has no HEAD commit yet; use --staged to inspect staged changes before the first commit.",
        );
    }

    let (old_source, new_source, scope_label, check_untracked) = if staged {
        diff_args.push("--cached".to_string());
        match base_spec {
            Some(BaseRefSpec::Single(ref_name)) => {
                diff_args.push(ref_name.clone());
                let scope = format!("staged vs {ref_name}");
                (
                    ContentSource::GitRef(ref_name),
                    ContentSource::GitIndex,
                    scope,
                    false,
                )
            }
            _ => {
                let old = if git_has_head(&repo_root, deadline).await {
                    ContentSource::GitRef("HEAD".to_string())
                } else {
                    ContentSource::Empty
                };
                (old, ContentSource::GitIndex, "staged".to_string(), false)
            }
        }
    } else {
        match base_spec {
            Some(BaseRefSpec::ThreeDotWorktree { raw, left }) => {
                if !git_has_head(&repo_root, deadline).await {
                    return ToolOutput::err(format!(
                        "Error: cannot resolve '{raw}' because repository has no HEAD commit."
                    ));
                }
                let merge_base = match git_merge_base(&repo_root, &left, "HEAD", deadline).await {
                    Ok(sha) => sha,
                    Err(err) => return ToolOutput::err(err),
                };
                let short_sha: String = merge_base.chars().take(7).collect();
                let scope = format!("{raw} (merge-base {short_sha})");
                diff_args.push(merge_base.clone());
                (
                    ContentSource::GitRef(merge_base),
                    ContentSource::Worktree,
                    scope,
                    true,
                )
            }
            Some(BaseRefSpec::ThreeDot { raw, left, right }) => {
                let merge_base = match git_merge_base(&repo_root, &left, &right, deadline).await {
                    Ok(sha) => sha,
                    Err(err) => return ToolOutput::err(err),
                };
                diff_args.push(raw.clone());
                (
                    ContentSource::GitRef(merge_base),
                    ContentSource::GitRef(right),
                    raw,
                    false,
                )
            }
            Some(BaseRefSpec::TwoDot { raw, left, right }) => {
                diff_args.push(raw.clone());
                (
                    ContentSource::GitRef(left),
                    ContentSource::GitRef(right),
                    raw,
                    false,
                )
            }
            Some(BaseRefSpec::Single(ref_name)) => {
                diff_args.push(ref_name.clone());
                let scope = format!("{ref_name}..WORKTREE");
                (
                    ContentSource::GitRef(ref_name),
                    ContentSource::Worktree,
                    scope,
                    true,
                )
            }
            None => {
                if git_has_head(&repo_root, deadline).await {
                    diff_args.push("HEAD".to_string());
                    (
                        ContentSource::GitRef("HEAD".to_string()),
                        ContentSource::Worktree,
                        "HEAD..WORKTREE".to_string(),
                        true,
                    )
                } else {
                    (
                        ContentSource::GitIndex,
                        ContentSource::Worktree,
                        "INDEX..WORKTREE".to_string(),
                        true,
                    )
                }
            }
        }
    };

    diff_args.extend(build_diff_pathspec_args(&repo_paths));

    let diff_fut = run_git(
        &repo_root,
        &diff_args,
        remaining_timeout_ms(deadline, GIT_DIFF_TIMEOUT_MS),
        MAX_DIFF_OUTPUT_BYTES + 1,
    );
    let untracked_fut = async {
        if check_untracked {
            list_untracked_files(&repo_root, &repo_paths, deadline).await
        } else {
            UntrackedScanResult::default()
        }
    };
    // The test graph and worktree callers can extend beyond the requested diff pathspec.
    let cross_file_worktree =
        checks_only || request.with_tests || (with_callers && check_untracked);
    let wider_changes = async {
        if synced_repo.is_some()
            && cross_file_worktree
            && (!check_untracked
                || !repo_paths.is_empty()
                || request.base.as_deref().is_some_and(|base| base != "HEAD"))
        {
            git::workspace_changes(&repo_root, deadline).await
        } else {
            (Vec::new(), None)
        }
    };
    let ((diff_out, gap), untracked, (additional_changes, changes_incomplete)) =
        tokio::join!(diff_fut, untracked_fut, wider_changes);
    if !git_ok(&diff_out) {
        return ToolOutput::err(format_git_failure("git diff", &diff_out));
    }
    let untracked_incomplete_reason = untracked.incomplete_reason;
    let untracked_files = untracked.files;

    let diff_truncated = gap.is_some() || diff_out.stdout.len() > MAX_DIFF_OUTPUT_BYTES;
    let diff_text = slice_utf8_bytes(&diff_out.stdout, MAX_DIFF_OUTPUT_BYTES);

    let parsed_files = parse_unified_diff(diff_text);
    let (catalog_current, worktree_hash) = if let Some(repo) = synced_repo.as_ref()
        && (check_untracked || cross_file_worktree)
    {
        let mut paths: BTreeSet<_> = additional_changes.into_iter().collect();
        if check_untracked {
            paths.extend(untracked_files.iter().cloned());
            paths.extend(
                parsed_files
                    .iter()
                    .flat_map(|diff| [&diff.old_path, &diff.new_path])
                    .filter(|p| !p.is_empty())
                    .cloned(),
            );
        }
        let repo = Arc::clone(repo);
        spawn_rayon(move || odb::worktree_cache_inputs(&repo, &paths))
            .await
            .unwrap_or((false, 0))
    } else {
        (true, 0)
    };
    let diff_cache_key = diff_cache_key.map(|key| {
        let mut hash = DefaultHasher::new();
        diff_text.hash(&mut hash);
        format!("{key}|diff={:x}|worktree={worktree_hash:x}", hash.finish())
    });
    #[cfg(test)]
    if let (Some(slot), Some(key)) = (observed_key, diff_cache_key.as_ref()) {
        let _ = slot.set(key.clone());
    }
    let catalog_current = catalog_current && changes_incomplete.is_none();
    let diff_cache_key = diff_cache_key.filter(|_| {
        !history_impact
            && catalog_current
            && !diff_truncated
            && untracked_incomplete_reason.is_none()
    });
    if let (Some(engine), Some(key)) = (workspace_engine, diff_cache_key.as_deref())
        && let Some(text) = engine.get_diff_cache(key)
    {
        return Report::complete(text).into_output();
    }
    let current_workspace = workspace_engine.filter(|_| catalog_current);
    let mut coverage = agyrs_core::continuation::Coverage::default();
    if diff_truncated || untracked_incomplete_reason.is_some() {
        coverage.scan_gap("git_incomplete");
    }

    let suggested = if request.with_tests || checks_only {
        let paths: Vec<String> = parsed_files
            .iter()
            .flat_map(|diff| [&diff.old_path, &diff.new_path])
            .chain(untracked_files.iter())
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        if paths.is_empty() {
            if checks_only {
                let hint =
                    unborn_staged_hint_if_needed(&repo_root, &scope_label, &repo_paths, deadline)
                        .await;
                let mut msg =
                    format!("No git diff changes detected; no affected tests to suggest.{hint}");
                if let Some(ref reason) = untracked_incomplete_reason {
                    msg.push_str(&format!("\n[warning: {reason}]"));
                }
                let budgeted = Report::bounded(msg, budget, coverage);
                if budgeted.coverage.complete()
                    && let (Some(engine), Some(key)) = (&workspace_engine, diff_cache_key)
                {
                    engine.put_diff_cache(key, budgeted.text.clone());
                }
                return budgeted.into_output();
            }
            None
        } else {
            let analyzer = Arc::clone(&ast_analyzer);
            let warning = untracked_incomplete_reason
                .as_ref()
                .filter(|_| checks_only)
                .map_or_else(String::new, |reason| format!("\n[warning: {reason}]"));
            let check_budget = if checks_only {
                budget.sub(&warning)
            } else {
                crate::workspace_io::DualBudget::new(budget.chars / 3, budget.bytes / 3)
            };
            let Some(suggestions) = crate::affected_tests::collect_checks(
                &repo_root,
                paths,
                analyzer,
                current_workspace,
                deadline,
                check_budget,
                history_ref.as_deref(),
            )
            .await
            else {
                return ToolOutput::err("Test discovery worker failed.");
            };
            coverage.merge(&suggestions.coverage);
            let mut text = suggestions.text;
            if checks_only {
                text.push_str(&warning);
                let report = Report::bounded(text, budget, coverage);
                if report.coverage.complete()
                    && let (Some(engine), Some(key)) = (&workspace_engine, diff_cache_key)
                {
                    engine.put_diff_cache(key, report.text.clone());
                }
                return report.into_output();
            }
            Some(text)
        }
    } else {
        None
    };

    // Reserve complete, executable check lines before spending the rest on the diff.
    let body_budget = suggested
        .as_deref()
        .map_or(budget, |s| budget.sub(s).sub("\n\n"));
    let (max_chars, max_bytes) = (body_budget.chars, body_budget.bytes);
    let append_checks = move |body: String| match suggested {
        Some(ref checks) if checks.is_empty() => body,
        Some(ref checks) if body.is_empty() => checks.clone(),
        Some(ref checks) => format!("{body}\n\n{checks}"),
        None => body,
    };

    enum FetchSlot {
        None,
        GitBlob(usize),
        Worktree(usize),
    }

    let mut pairs: Vec<FileVersionPair> =
        Vec::with_capacity(parsed_files.len() + untracked_files.len());
    let mut pair_fetch_slots: Vec<(usize, FetchSlot, FetchSlot)> = Vec::new();
    let mut git_requests: Vec<BlobFetchRequest> = Vec::new();
    let mut worktree_paths: Vec<String> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::with_capacity(parsed_files.len());
    let mut ast_analyzed_count = 0usize;

    let mut enqueue_fetch =
        |source: &ContentSource, rel_path: &str, oid_hex: Option<&str>| -> FetchSlot {
            if rel_path.is_empty() {
                return FetchSlot::None;
            }
            match source {
                ContentSource::Empty => FetchSlot::None,
                ContentSource::Worktree => {
                    let idx = worktree_paths.len();
                    worktree_paths.push(rel_path.to_string());
                    FetchSlot::Worktree(idx)
                }
                ContentSource::GitIndex => {
                    let idx = git_requests.len();
                    git_requests.push(BlobFetchRequest {
                        spec: format!(":{rel_path}"),
                        oid_hex: oid_hex.map(str::to_string),
                    });
                    FetchSlot::GitBlob(idx)
                }
                ContentSource::GitRef(git_ref) => {
                    let idx = git_requests.len();
                    git_requests.push(BlobFetchRequest {
                        spec: format!("{git_ref}:{rel_path}"),
                        oid_hex: oid_hex.map(str::to_string),
                    });
                    FetchSlot::GitBlob(idx)
                }
            }
        };

    for diff in parsed_files {
        if !diff.new_path.is_empty() {
            seen_paths.insert(diff.new_path.clone());
        }
        let probe_path = if !diff.new_path.is_empty() {
            repo_root.join(&diff.new_path)
        } else {
            repo_root.join(&diff.old_path)
        };
        let ast_supported = ast_analyzer.is_supported_path(&probe_path);

        if diff.is_binary || !ast_supported {
            pairs.push(skipped_pair(diff, ast_supported, None));
            continue;
        }
        if is_lockfile_path(&probe_path) {
            pairs.push(skipped_pair(diff, true, Some("lockfile".to_string())));
            continue;
        }
        if ast_analyzed_count >= MAX_AST_FILES {
            pairs.push(skipped_pair(
                diff,
                true,
                Some(format!("exceeded {MAX_AST_FILES}-file AST analysis cap")),
            ));
            continue;
        }
        ast_analyzed_count += 1;

        let old_slot = if diff.status == FileDiffStatus::Added {
            FetchSlot::None
        } else {
            enqueue_fetch(&old_source, &diff.old_path, diff.old_oid.as_deref())
        };
        let new_slot = if diff.status == FileDiffStatus::Deleted {
            FetchSlot::None
        } else {
            enqueue_fetch(&new_source, &diff.new_path, diff.new_oid.as_deref())
        };

        let pair_idx = pairs.len();
        pairs.push(skipped_pair(diff, true, None));
        pair_fetch_slots.push((pair_idx, old_slot, new_slot));
    }

    let mut remaining_untracked: Vec<String> = Vec::new();
    let mut untracked_candidates: Vec<(String, usize)> = Vec::new();
    for rel in untracked_files {
        if !seen_paths.insert(rel.clone()) {
            continue;
        }
        let probe_path = repo_root.join(&rel);
        if is_lockfile_path(&probe_path) {
            continue;
        }
        if !ast_analyzer.is_supported_path(&probe_path) {
            remaining_untracked.push(rel);
            continue;
        }
        if ast_analyzed_count >= MAX_AST_FILES {
            coverage.scan_gap("ast_file_limit");
            remaining_untracked.push(rel);
            continue;
        }
        let wt_idx = worktree_paths.len();
        worktree_paths.push(rel.clone());
        untracked_candidates.push((rel, wt_idx));
    }

    let wt_root = repo_root.clone();
    let wt_repo = synced_repo;
    let wt_fut = tokio::task::spawn_blocking(move || {
        batch_load_worktree_files(&wt_root, &worktree_paths, wt_repo.as_deref())
    });
    let git_fut = batch_load_git_blobs(&repo_root, git_requests, deadline);
    let (wt_join, mut git_results) = tokio::join!(wt_fut, git_fut);
    let WorktreeBatchLoad {
        files: mut wt_results,
        stale_ram_detected,
    } = match wt_join {
        Ok(loaded) => loaded,
        Err(_) => return ToolOutput::err("Internal error: worktree file loader panicked."),
    };

    let take_slot = |slot: FetchSlot,
                     git_res: &mut [Result<Option<String>, String>],
                     wt_res: &mut [Result<Option<String>, String>]|
     -> Result<Option<String>, String> {
        match slot {
            FetchSlot::None => Ok(None),
            FetchSlot::GitBlob(i) => std::mem::replace(&mut git_res[i], Ok(None)),
            FetchSlot::Worktree(i) => match std::mem::replace(&mut wt_res[i], Ok(None)) {
                Ok(None) => Err("missing or non-regular worktree file".into()),
                result => result,
            },
        }
    };

    for (pair_idx, old_slot, new_slot) in pair_fetch_slots {
        let mut skipped_reason = None;
        let old_text = take_slot(old_slot, &mut git_results, &mut wt_results).unwrap_or_else(|r| {
            skipped_reason = Some(r);
            None
        });
        let new_text = if skipped_reason.is_some() {
            None
        } else {
            take_slot(new_slot, &mut git_results, &mut wt_results).unwrap_or_else(|r| {
                skipped_reason = Some(r);
                None
            })
        };
        let pair = &mut pairs[pair_idx];
        pair.old_text = old_text;
        pair.new_text = new_text;
        pair.skipped_reason = skipped_reason;
    }

    for (rel, wt_idx) in untracked_candidates {
        if ast_analyzed_count >= MAX_AST_FILES {
            coverage.scan_gap("ast_file_limit");
            remaining_untracked.push(rel);
            continue;
        }
        let res = std::mem::replace(&mut wt_results[wt_idx], Ok(None));
        match res {
            Ok(Some(text)) => {
                ast_analyzed_count += 1;
                let added_lines = text.lines().count();
                let new_ranges = if added_lines > 0 {
                    vec![LineRange {
                        start: 1,
                        end: added_lines,
                    }]
                } else {
                    Vec::new()
                };
                pairs.push(FileVersionPair {
                    diff: ParsedFileDiff {
                        status: FileDiffStatus::Added,
                        old_path: String::new(),
                        new_path: rel,
                        old_oid: None,
                        new_oid: None,
                        old_ranges: Vec::new(),
                        new_ranges,
                        added_lines,
                        removed_lines: 0,
                        is_binary: false,
                    },
                    old_text: None,
                    new_text: Some(text),
                    ast_supported: true,
                    is_untracked: true,
                    skipped_reason: None,
                });
            }
            Err(reason) if reason == "binary file" => {}
            Ok(None) | Err(_) => {
                coverage.scan_gap("skipped_files");
                remaining_untracked.push(rel);
            }
        }
    }

    if remaining_untracked.len() > 5 {
        coverage.omit("untracked_preview_limit");
    }
    if pairs.is_empty() {
        let mut msg =
            format_no_diff_output(&remaining_untracked, untracked_incomplete_reason.as_deref());
        let hint =
            unborn_staged_hint_if_needed(&repo_root, &scope_label, &repo_paths, deadline).await;
        msg.push_str(hint);
        let mut budgeted = Report::bounded(msg, body_budget, coverage);
        budgeted.text = append_checks(budgeted.text);
        if budgeted.coverage.complete()
            && !stale_ram_detected
            && untracked_incomplete_reason.is_none()
            && let (Some(engine), Some(key)) = (&workspace_engine, diff_cache_key)
        {
            engine.put_diff_cache(key, budgeted.text.clone());
        }
        return budgeted.into_output();
    }

    let symbol_root = repo_root.clone();
    let symbol_analyzer = Arc::clone(&ast_analyzer);
    let Some(summaries) = spawn_rayon(move || {
        pairs
            .par_iter()
            .map(|pair| analyze_file_symbols(pair, &symbol_root, symbol_analyzer.as_ref()))
            .collect::<Vec<FileImpactSummary>>()
    })
    .await
    else {
        return ToolOutput::err("Internal error: diff_impact worker panicked.");
    };
    let collected = with_callers.then(|| collect_caller_targets(&summaries));
    let caller_source = match (&collected, &new_source) {
        (Some(collected), ContentSource::GitIndex | ContentSource::GitRef(_))
            if !collected.targets.is_empty() =>
        {
            callers_git::load_revision_callers(
                &repo_root,
                &new_source,
                &collected.targets,
                ast_analyzer.as_ref(),
                deadline,
            )
            .await
        }
        _ => CallerSource::Workspace(if stale_ram_detected {
            None
        } else {
            current_workspace
        }),
    };
    let compute_result = spawn_rayon(move || {
        let (caller_scan, skipped_caller_symbols, noise_skipped_symbols) =
            if let Some(collected) = collected {
                let caller_scan = scan_callers(
                    &repo_root,
                    &collected.targets,
                    max_callers_per_symbol,
                    ast_analyzer.as_ref(),
                    caller_source,
                    deadline,
                );
                (
                    caller_scan,
                    collected.skipped_symbols,
                    collected.noise_skipped_symbols,
                )
            } else {
                (callers::CallerScanResult::default(), Vec::new(), Vec::new())
            };

        let untracked_incomplete = untracked_incomplete_reason.is_some();
        let rendered = format_diff_impact_output(&DiffImpactRenderInput {
            scope_label: &scope_label,
            summaries: &summaries,
            caller_reports: &caller_scan.reports,
            with_callers,
            caller_scan_truncated: caller_scan.truncated,
            skipped_caller_symbols: &skipped_caller_symbols,
            noise_skipped_symbols: &noise_skipped_symbols,
            diff_truncated,
            untracked_files: &remaining_untracked,
            untracked_incomplete_reason: untracked_incomplete_reason.as_deref(),
            max_chars,
            max_bytes,
        });
        let cacheable = !caller_scan.truncated
            && !caller_scan.stale_ram_detected
            && !diff_truncated
            && !untracked_incomplete;
        (rendered, cacheable)
    })
    .await;

    match compute_result {
        Some((mut report, cacheable)) => {
            report.coverage.merge(&coverage);
            report.text = append_checks(report.text);
            if cacheable
                && report.coverage.complete()
                && !stale_ram_detected
                && let (Some(engine), Some(key)) = (&workspace_engine, diff_cache_key)
            {
                engine.put_diff_cache(key, report.text.clone());
            }
            report.into_output()
        }
        None => ToolOutput::err("Internal error: diff_impact worker panicked."),
    }
}

pub async fn run_diff_impact(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let request = match parse_diff_impact_from_json(&args) {
        Ok(req) => req,
        Err(err) => return err,
    };
    run_diff_impact_request(request, base_cwd, config, ast_analyzer).await
}

#[cfg(test)]
mod post_sync_test_hook {
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, OnceLock};

    type Key = Arc<OnceLock<String>>;
    type Hook = (Box<dyn FnOnce() + Send>, Key);

    fn hooks() -> &'static Mutex<HashMap<PathBuf, Hook>> {
        static HOOKS: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(crate) fn register(repo_root: PathBuf, hook: impl FnOnce() + Send + 'static) -> Key {
        let key = Key::default();
        hooks()
            .lock()
            .insert(repo_root, (Box::new(hook), Arc::clone(&key)));
        key
    }

    pub(crate) fn clear(repo_root: &Path) {
        hooks().lock().remove(repo_root);
    }

    pub(crate) fn run(repo_root: &Path) -> Option<Key> {
        let (hook, key) = hooks().lock().remove(repo_root)?;
        hook();
        Some(key)
    }
}

#[cfg(test)]
pub(crate) use post_sync_test_hook::{
    clear as clear_post_sync_hook, register as register_post_sync_hook,
    run as run_post_sync_test_hook,
};

#[cfg(test)]
mod strict_arg_tests {
    use super::parse_diff_impact_from_json;
    use serde_json::json;

    #[test]
    fn diff_impact_rejects_unknown_keys_and_bad_types() {
        let ok =
            parse_diff_impact_from_json(&json!({ "toolSummary": "Check diff", "staged": true }));
        assert!(ok.is_ok());

        let typo = parse_diff_impact_from_json(&json!({ "with_caller": false })).unwrap_err();
        assert!(
            typo.text.contains("did you mean 'with_callers'"),
            "{}",
            typo.text
        );

        let legacy = parse_diff_impact_from_json(&json!({ "withCallers": false })).unwrap_err();
        assert!(
            legacy.text.contains("did you mean 'with_callers'"),
            "{}",
            legacy.text
        );

        let bad_bool = parse_diff_impact_from_json(&json!({ "staged": "yes" })).unwrap_err();
        assert!(bad_bool.text.contains("'staged'"), "{}", bad_bool.text);
    }
}
