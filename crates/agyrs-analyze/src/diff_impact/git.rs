//! Git ref validation, subprocess execution, and blob/worktree file loading for `diff_impact`.

use crate::workspace_io::resolve_canonical_paths;
use agyrs_core::args::parse_strict_optional_bool;
#[cfg(test)]
use agyrs_core::encoding::read_text_file;
use agyrs_core::encoding::{DecodedText, RequestedEncoding, TextEncodingError, decode_text_buffer};
use agyrs_core::git::{
    HARDENED_GIT_BASE_ARGS, exec_hardened_git_capture, exec_hardened_git_raw_async,
    hardened_git_env_for_dir,
};
use agyrs_core::lang::LOCKFILE_NAMES;
use agyrs_core::paths::{
    canonicalize_best_effort, infer_common_existing_dir, is_full_abs_path, rel_posix_under,
};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tokio::process::Command;

pub(super) const MAX_DIFF_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_UNTRACKED_OUTPUT_BYTES: usize = 64 * 1024;
pub(super) const MAX_AST_FILE_BYTES: usize = 2 * 1024 * 1024;
pub(super) const GIT_SHOW_TIMEOUT_MS: u64 = 10_000;
pub(super) const GIT_DIFF_TIMEOUT_MS: u64 = 20_000;

/// `pack_context` infers diff mode from a nonblank base or staged changes.
pub(crate) fn parse_optional_diff(
    obj: &Map<String, Value>,
) -> Result<(bool, Option<String>, bool), String> {
    let explicit_diff = parse_strict_optional_bool(obj.get("diff"), "diff")?;
    let base = match obj.get("base") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
        Some(_) => return Err("Error: 'base' must be a git ref string.".into()),
    };
    let staged = parse_strict_optional_bool(obj.get("staged"), "staged")?.unwrap_or(false);
    let implied_diff = base.is_some() || staged;
    if explicit_diff == Some(false) && implied_diff {
        return Err("Error: 'base'/'staged' cannot be combined with diff=false.".into());
    }
    Ok((explicit_diff.unwrap_or(implied_diff), base, staged))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BaseRefSpec {
    Single(String),
    TwoDot {
        raw: String,
        left: String,
        right: String,
    },
    ThreeDot {
        raw: String,
        left: String,
        right: String,
    },
    ThreeDotWorktree {
        raw: String,
        left: String,
    },
}

fn format_literal_git_pathspec(raw: &str) -> String {
    let mut normalized = raw.replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }
    let trimmed = normalized.trim_start_matches('/').trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        ".".to_string()
    } else if trimmed.starts_with(":(") {
        trimmed.to_string()
    } else {
        format!(":(literal){trimmed}")
    }
}

/// Builds git pathspec arguments (`-- ...`) that exclude common lockfiles upfront
/// unless a user path explicitly targets that lockfile.
pub(crate) fn build_diff_pathspec_args(repo_paths: &[String]) -> Vec<String> {
    let mut args = Vec::with_capacity(repo_paths.len() + LOCKFILE_NAMES.len() + 2);
    args.push("--".to_string());
    if repo_paths.is_empty() {
        args.push(".".to_string());
    } else {
        args.extend(repo_paths.iter().map(|p| format_literal_git_pathspec(p)));
    }
    for &lock in LOCKFILE_NAMES {
        let explicitly_requested = repo_paths.iter().any(|p| {
            let norm = p.replace('\\', "/");
            norm.trim_end_matches('/')
                .rsplit('/')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(lock))
        });
        if !explicitly_requested {
            args.push(format!(":(glob,exclude)**/{lock}"));
        }
    }
    args
}

#[derive(Debug, Clone)]
pub(crate) enum ContentSource {
    Empty,
    GitRef(String),
    GitIndex,
    Worktree,
}

fn validate_range_endpoints(
    left: &str,
    right: &str,
    raw_full: &str,
) -> Result<(String, String), String> {
    if left.is_empty() && right.is_empty() {
        return Err(format!("Error: invalid empty git range '{raw_full}'."));
    }
    for part in [left, right] {
        if part.starts_with('-') {
            return Err(format!(
                "Error: invalid git ref '{raw_full}' (flag-like component '{part}' is not allowed)."
            ));
        }
    }
    let or_head = |s: &str| if s.is_empty() { "HEAD" } else { s }.to_string();
    Ok((or_head(left), or_head(right)))
}

/// Validates an optional `base` git ref or range (`a..b`, `a...b`, `a...WORKTREE`) against flag
/// injection and splits range syntax into `BaseRefSpec`.
pub(crate) fn validate_git_base_ref(raw: &str) -> Result<BaseRefSpec, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Error: 'base' must be a non-empty git ref or range.".to_string());
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "Error: invalid git ref '{trimmed}' (must not start with '-')."
        ));
    }

    if let Some((left, right)) = trimmed.split_once("...") {
        if right.eq_ignore_ascii_case("WORKTREE") {
            if left.is_empty() {
                return Err(format!(
                    "Error: invalid git range '{trimmed}' (missing base ref before '...WORKTREE')."
                ));
            }
            if left.starts_with('-') {
                return Err(format!(
                    "Error: invalid git ref '{trimmed}' (flag-like component '{left}' is not allowed)."
                ));
            }
            return Ok(BaseRefSpec::ThreeDotWorktree {
                raw: trimmed.to_string(),
                left: left.to_string(),
            });
        }
        let (left, right) = validate_range_endpoints(left, right, trimmed)?;
        return Ok(BaseRefSpec::ThreeDot {
            raw: trimmed.to_string(),
            left,
            right,
        });
    }

    if let Some((left, right)) = trimmed.split_once("..") {
        let (left, right) = validate_range_endpoints(left, right, trimmed)?;
        return Ok(BaseRefSpec::TwoDot {
            raw: trimmed.to_string(),
            left,
            right,
        });
    }

    Ok(BaseRefSpec::Single(trimmed.to_string()))
}

pub(crate) fn validate_base_and_staged_spec(
    base: Option<&str>,
    staged: bool,
) -> Result<Option<BaseRefSpec>, String> {
    let base_spec = match base {
        None => None,
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => Some(validate_git_base_ref(raw)?),
    };

    if staged {
        match base_spec {
            Some(BaseRefSpec::ThreeDotWorktree { .. }) => {
                return Err(
                    "Error: 'base' with '...WORKTREE' cannot be combined with 'staged: true'."
                        .to_string(),
                );
            }
            Some(BaseRefSpec::TwoDot { .. } | BaseRefSpec::ThreeDot { .. }) => {
                return Err(
                    "Error: 'base' cannot be a commit range ('..' / '...') when 'staged' is true."
                        .to_string(),
                );
            }
            _ => {}
        }
    }

    Ok(base_spec)
}

pub(super) fn remaining_timeout_ms(deadline: Instant, cap_ms: u64) -> u64 {
    let rem = deadline.saturating_duration_since(Instant::now());
    let ms = u64::try_from(rem.as_millis()).unwrap_or(cap_ms);
    ms.min(cap_ms).max(1)
}

pub(super) async fn run_git(
    cwd: &Path,
    sub_args: &[String],
    timeout_ms: u64,
    max_output_bytes: usize,
) -> (agyrs_core::process::ExecOutput, Option<usize>) {
    let mut full = Vec::with_capacity(HARDENED_GIT_BASE_ARGS.len() + sub_args.len());
    full.extend(HARDENED_GIT_BASE_ARGS.iter().map(|s| (*s).to_string()));
    full.extend(sub_args.iter().cloned());
    exec_hardened_git_capture(&full, cwd, timeout_ms, max_output_bytes).await
}

fn format_git_failure_body(context: &str, out: &agyrs_core::process::ExecOutput) -> String {
    if let Some(ref err) = out.error {
        return format!(
            "{context} failed: {}",
            err.lines().next().unwrap_or(err).trim()
        );
    }
    if out.timed_out {
        return format!("{context} timed out");
    }
    let detail = if !out.stderr.trim().is_empty() {
        out.stderr.trim()
    } else {
        out.stdout.trim()
    };
    if detail.is_empty() {
        format!(
            "{context} exited with code {}",
            out.exit_code
                .map_or_else(|| "unknown".to_string(), |c| c.to_string())
        )
    } else {
        format!("{context} failed: {detail}")
    }
}

pub(super) fn format_git_failure(context: &str, out: &agyrs_core::process::ExecOutput) -> String {
    let body = format_git_failure_body(context, out);
    if body.ends_with("timed out") || body.contains("exited with code ") {
        format!("Error: {body}.")
    } else {
        format!("Error: {body}")
    }
}

pub(super) fn git_ok(out: &agyrs_core::process::ExecOutput) -> bool {
    out.error.is_none() && !out.timed_out && out.exit_code == Some(0)
}

pub(super) fn hardened_git_command(cwd: &Path, sub_args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(HARDENED_GIT_BASE_ARGS)
        .args(sub_args)
        .current_dir(cwd)
        .kill_on_drop(true);
    for (k, v) in hardened_git_env_for_dir(cwd) {
        cmd.env(k, v);
    }
    cmd
}

pub(super) fn map_decoded_text(
    res: Result<DecodedText, TextEncodingError>,
) -> Result<Option<String>, String> {
    match res {
        Ok(decoded) => Ok(Some(decoded.raw_content)),
        Err(TextEncodingError::BinaryFile(_)) => Err("binary file".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

pub(super) async fn resolve_target_repo_root(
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
pub(crate) async fn resolve_repo_root(cwd: &Path, deadline: Instant) -> Result<PathBuf, String> {
    if let Some(fast_root) = super::odb::try_fast_repo_root(cwd) {
        return Ok(fast_root);
    }
    let args = ["rev-parse", "--show-toplevel"].map(str::to_string);
    let (out, _) = run_git(cwd, &args, remaining_timeout_ms(deadline, 5_000), 16 * 1024).await;
    if !git_ok(&out) {
        return Err(format_git_failure(
            "not a git repository (git rev-parse --show-toplevel)",
            &out,
        ));
    }
    let trimmed = out.stdout.trim();
    if trimmed.is_empty() {
        return Err("Error: git rev-parse --show-toplevel returned empty path.".to_string());
    }
    Ok(canonicalize_best_effort(Path::new(trimmed)))
}

pub(super) async fn unborn_staged_hint_if_needed(
    repo_root: &Path,
    scope_label: &str,
    repo_paths: &[String],
    deadline: Instant,
) -> &'static str {
    if scope_label != "INDEX..WORKTREE" {
        return "";
    }
    let mut args = vec![
        "diff".to_string(),
        "--cached".to_string(),
        "--name-only".to_string(),
    ];
    args.extend(build_diff_pathspec_args(repo_paths));
    let (out, _) = run_git(
        repo_root,
        &args,
        remaining_timeout_ms(deadline, GIT_DIFF_TIMEOUT_MS),
        64 * 1024,
    )
    .await;
    if git_ok(&out) && !out.stdout.is_empty() {
        "\nHint: repository has no HEAD commit yet and has staged changes; re-run with --staged to inspect them."
    } else {
        ""
    }
}

pub(super) async fn git_has_head(repo_root: &Path, deadline: Instant) -> bool {
    if let Some(fast) = super::odb::try_fast_has_head(repo_root) {
        return fast;
    }
    let args = ["rev-parse", "--verify", "--quiet", "HEAD"].map(str::to_string);
    let (out, _) = run_git(
        repo_root,
        &args,
        remaining_timeout_ms(deadline, 3_000),
        4 * 1024,
    )
    .await;
    git_ok(&out)
}

pub(super) async fn git_merge_base(
    repo_root: &Path,
    left: &str,
    right: &str,
    deadline: Instant,
) -> Result<String, String> {
    let args = [
        "merge-base".to_string(),
        left.to_string(),
        right.to_string(),
    ];
    let (out, _) = run_git(
        repo_root,
        &args,
        remaining_timeout_ms(deadline, 5_000),
        4 * 1024,
    )
    .await;
    if !git_ok(&out) {
        if out.error.is_none()
            && !out.timed_out
            && out.exit_code == Some(1)
            && out.stderr.trim().is_empty()
            && out.stdout.trim().is_empty()
        {
            return Err(format!(
                "Error: git merge-base found no common ancestor between '{left}' and '{right}'."
            ));
        }
        return Err(format_git_failure("git merge-base", &out));
    }
    let sha = out.stdout.trim();
    if sha.is_empty() {
        return Err("Error: git merge-base returned empty commit SHA.".to_string());
    }
    Ok(sha.to_string())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UntrackedScanResult {
    pub files: Vec<String>,
    pub incomplete_reason: Option<String>,
}

pub(crate) fn parse_nul_path_records(
    out: &agyrs_core::process::ExecOutput,
    gap: Option<usize>,
    cmd_label: &str,
    item_kind: &str,
    max_bytes: usize,
) -> (Vec<String>, Option<String>) {
    if !git_ok(out) {
        return (Vec::new(), Some(format_git_failure_body(cmd_label, out)));
    }

    let mut truncated = out.stdout.len() > max_bytes || gap.is_some();
    let complete_prefix = if out.stdout.is_empty() {
        ""
    } else if let Some(last_nul) = out.stdout.rfind('\0') {
        if last_nul + 1 < out.stdout.len() {
            truncated = true;
        }
        &out.stdout[..=last_nul]
    } else {
        truncated = true;
        ""
    };

    let mut files = Vec::new();
    // Drop exactly the record spanning the capture gap. The same characters
    // in an actual file name do not indicate truncation.
    let mut offset = 0;
    for record in complete_prefix.split_terminator('\0') {
        let start = offset;
        offset += record.len() + 1;
        if gap.is_some_and(|gap| (start..offset).contains(&gap)) {
            continue;
        }
        if !record.is_empty() {
            files.push(record.to_string());
        }
    }

    let incomplete_reason = truncated.then(|| {
        format!(
            "{cmd_label} output truncated at {max_bytes} bytes; some {item_kind} may be omitted"
        )
    });
    (files, incomplete_reason)
}

pub(crate) fn parse_untracked_ls_files_output(
    out: &agyrs_core::process::ExecOutput,
    gap: Option<usize>,
    max_bytes: usize,
) -> UntrackedScanResult {
    let (files, incomplete_reason) =
        parse_nul_path_records(out, gap, "git ls-files", "untracked files", max_bytes);
    UntrackedScanResult {
        files,
        incomplete_reason,
    }
}

/// Include changes outside a path-scoped diff when tests or callers depend on the worktree.
pub(crate) async fn workspace_changes(
    repo_root: &Path,
    deadline: Instant,
) -> (Vec<String>, Option<String>) {
    let args = [
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--no-renames",
        "-z",
    ]
    .map(str::to_owned);
    let (out, gap) = run_git(
        repo_root,
        &args,
        remaining_timeout_ms(deadline, 3_000),
        MAX_UNTRACKED_OUTPUT_BYTES,
    )
    .await;
    let (records, incomplete) = parse_nul_path_records(
        &out,
        gap,
        "git status",
        "worktree changes",
        MAX_UNTRACKED_OUTPUT_BYTES,
    );
    // --no-renames gives one "XY path" record per changed index/worktree name.
    let paths: Option<Vec<_>> = records
        .into_iter()
        .map(|record| (record.as_bytes().get(2) == Some(&b' ')).then(|| record[3..].to_owned()))
        .collect();
    match paths {
        Some(paths) => (paths, incomplete),
        None => (Vec::new(), Some("invalid git status record".to_string())),
    }
}

pub(crate) async fn list_untracked_files(
    repo_root: &Path,
    repo_paths: &[String],
    deadline: Instant,
) -> UntrackedScanResult {
    let mut args = vec![
        "ls-files".to_string(),
        "--others".to_string(),
        "--exclude-standard".to_string(),
        "-z".to_string(),
    ];
    if !repo_paths.is_empty() {
        args.push("--".to_string());
        args.extend(repo_paths.iter().map(|p| format_literal_git_pathspec(p)));
    }
    let (out, gap) = run_git(
        repo_root,
        &args,
        remaining_timeout_ms(deadline, 3_000),
        MAX_UNTRACKED_OUTPUT_BYTES,
    )
    .await;
    parse_untracked_ls_files_output(&out, gap, MAX_UNTRACKED_OUTPUT_BYTES)
}

pub(crate) struct ChangedRepoFiles {
    pub files: Vec<String>,
    pub incomplete_reason: Option<String>,
}

pub(super) const UNBORN_HEAD_HINT: &str = "Error: repository has no HEAD commit yet. Omit --base HEAD and use --staged (JSON: omit 'base' and set 'staged' to true).";

/// Lists deduplicated, sorted repo-relative POSIX paths for files added/copied/modified/renamed
/// (plus untracked files when comparing against worktree) that currently exist on disk.
pub(crate) async fn list_changed_repo_files(
    repo_root: &Path,
    base: Option<&str>,
    staged: bool,
    deadline: Instant,
) -> Result<ChangedRepoFiles, String> {
    let base_spec = validate_base_and_staged_spec(base, staged)?;
    if let Some(BaseRefSpec::Single(ref_name)) = &base_spec
        && ref_name == "HEAD"
        && !git_has_head(repo_root, deadline).await
    {
        return Err(UNBORN_HEAD_HINT.to_string());
    }

    let mut diff_args: Vec<String> = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--name-only",
        "-z",
        "--diff-filter=ACMR",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    let check_untracked = if staged {
        diff_args.push("--cached".to_string());
        if let Some(BaseRefSpec::Single(ref_name)) = base_spec {
            diff_args.push(ref_name);
        }
        false
    } else {
        match base_spec {
            Some(BaseRefSpec::ThreeDotWorktree { raw, left }) => {
                if !git_has_head(repo_root, deadline).await {
                    return Err(format!(
                        "Error: cannot resolve '{raw}' because repository has no HEAD commit."
                    ));
                }
                let merge_base = git_merge_base(repo_root, &left, "HEAD", deadline).await?;
                diff_args.push(merge_base);
                true
            }
            Some(BaseRefSpec::ThreeDot { raw, .. } | BaseRefSpec::TwoDot { raw, .. }) => {
                diff_args.push(raw);
                false
            }
            Some(BaseRefSpec::Single(ref_name)) => {
                diff_args.push(ref_name);
                true
            }
            None => {
                if git_has_head(repo_root, deadline).await {
                    diff_args.push("HEAD".to_string());
                }
                true
            }
        }
    };
    diff_args.extend(build_diff_pathspec_args(&[]));

    let diff_fut = run_git(
        repo_root,
        &diff_args,
        remaining_timeout_ms(deadline, GIT_DIFF_TIMEOUT_MS),
        MAX_DIFF_OUTPUT_BYTES + 1,
    );
    let untracked_fut = async {
        if check_untracked {
            list_untracked_files(repo_root, &[], deadline).await
        } else {
            UntrackedScanResult::default()
        }
    };
    let ((diff_out, gap), untracked) = tokio::join!(diff_fut, untracked_fut);
    if !git_ok(&diff_out) {
        return Err(format_git_failure("git diff", &diff_out));
    }

    let (diff_paths, diff_incomplete) = parse_nul_path_records(
        &diff_out,
        gap,
        "git diff --name-only",
        "changed files",
        MAX_DIFF_OUTPUT_BYTES,
    );
    let mut reasons = Vec::new();
    if let Some(reason) = diff_incomplete {
        reasons.push(reason);
    }
    if let Some(reason) = untracked.incomplete_reason {
        reasons.push(reason);
    }
    let incomplete_reason = (!reasons.is_empty()).then(|| reasons.join("; "));
    let mut unique = BTreeSet::new();
    for rel in diff_paths.into_iter().chain(untracked.files) {
        let norm = rel.replace('\\', "/");
        if !norm.is_empty() && repo_root.join(&norm).is_file() {
            unique.insert(norm);
        }
    }
    Ok(ChangedRepoFiles {
        files: unique.into_iter().collect(),
        incomplete_reason,
    })
}

#[cfg(test)]
pub(crate) async fn fetch_file_content(
    repo_root: &Path,
    source: &ContentSource,
    rel_path: &str,
    deadline: Instant,
) -> Result<Option<String>, String> {
    if rel_path.is_empty() {
        return Ok(None);
    }
    match source {
        ContentSource::Empty => Ok(None),
        ContentSource::Worktree => {
            let abs = repo_root.join(rel_path);
            let meta = match std::fs::metadata(&abs) {
                Ok(m) if m.is_file() => m,
                Ok(_) => return Ok(None),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.to_string()),
            };
            if meta.len() > MAX_AST_FILE_BYTES as u64 {
                return Err("exceeds 2 MiB limit".to_string());
            }
            map_decoded_text(read_text_file(&abs, RequestedEncoding::Auto, false))
        }
        ContentSource::GitIndex => {
            fetch_git_blob(repo_root, &format!(":{rel_path}"), deadline).await
        }
        ContentSource::GitRef(git_ref) => {
            fetch_git_blob(repo_root, &format!("{git_ref}:{rel_path}"), deadline).await
        }
    }
}

pub(super) async fn fetch_git_blob(
    repo_root: &Path,
    spec: &str,
    deadline: Instant,
) -> Result<Option<String>, String> {
    if Instant::now() >= deadline {
        return Err("git show skipped: diff_impact deadline exceeded".into());
    }
    let args = ["show", "--no-ext-diff", "--no-textconv", spec];
    let out = exec_hardened_git_raw_async(
        &args,
        repo_root,
        remaining_timeout_ms(deadline, GIT_SHOW_TIMEOUT_MS),
        MAX_AST_FILE_BYTES + 1,
        16 * 1024,
    )
    .await;
    if out.error.is_some() || out.timed_out || out.exit_code != Some(0) {
        let compat = agyrs_core::process::ExecOutput {
            exit_code: out.exit_code,
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: out.stderr,
            timed_out: out.timed_out,
            error: out.error,
        };
        return Err(format_git_failure_body("git show", &compat));
    }
    if out.stdout.len() > MAX_AST_FILE_BYTES {
        return Err("exceeds 2 MiB limit".to_string());
    }
    map_decoded_text(decode_text_buffer(
        &out.stdout,
        spec,
        RequestedEncoding::Auto,
        false,
    ))
}
