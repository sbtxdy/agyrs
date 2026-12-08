//! Git ref validation, subprocess execution, and blob/worktree file loading for `diff_impact`.

#[cfg(test)]
use agyrs_core::encoding::read_text_file;
use agyrs_core::encoding::{DecodedText, RequestedEncoding, TextEncodingError, decode_text_buffer};
use agyrs_core::git::{HARDENED_GIT_BASE_ARGS, exec_hardened_git_async, hardened_git_env_for_dir};
use agyrs_core::lang::LOCKFILE_NAMES;
use agyrs_core::paths::canonicalize_best_effort;
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::task::JoinHandle;

pub(super) const MAX_DIFF_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_UNTRACKED_OUTPUT_BYTES: usize = 64 * 1024;
pub(super) const MAX_AST_FILE_BYTES: usize = 2 * 1024 * 1024;
pub(super) const GIT_SHOW_TIMEOUT_MS: u64 = 10_000;
pub(super) const GIT_DIFF_TIMEOUT_MS: u64 = 20_000;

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
    ms.min(cap_ms).max(100)
}

pub(super) async fn run_git(
    cwd: &Path,
    sub_args: &[String],
    timeout_ms: u64,
    max_output_bytes: usize,
) -> agyrs_core::process::ExecOutput {
    let mut full = Vec::with_capacity(HARDENED_GIT_BASE_ARGS.len() + sub_args.len());
    full.extend(HARDENED_GIT_BASE_ARGS.iter().map(|s| (*s).to_string()));
    full.extend(sub_args.iter().cloned());
    exec_hardened_git_async(&full, cwd, timeout_ms, max_output_bytes).await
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

pub(crate) async fn resolve_repo_root(cwd: &Path, deadline: Instant) -> Result<PathBuf, String> {
    if let Some(fast_root) = super::odb::try_fast_repo_root(cwd) {
        return Ok(fast_root);
    }
    let args = ["rev-parse", "--show-toplevel"].map(str::to_string);
    let out = run_git(cwd, &args, remaining_timeout_ms(deadline, 5_000), 16 * 1024).await;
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

pub(super) async fn git_has_head(repo_root: &Path, deadline: Instant) -> bool {
    if let Some(fast) = super::odb::try_fast_has_head(repo_root) {
        return fast;
    }
    let args = ["rev-parse", "--verify", "--quiet", "HEAD"].map(str::to_string);
    let out = run_git(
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
    let out = run_git(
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
    cmd_label: &str,
    item_kind: &str,
    max_bytes: usize,
) -> (Vec<String>, Option<String>) {
    if !git_ok(out) {
        return (Vec::new(), Some(format_git_failure_body(cmd_label, out)));
    }

    let mut truncated = out.stdout.len() > max_bytes || out.stdout.contains("...[truncated ");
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
    // Bounded process capture inserts `\n...[truncated N bytes]...\n` between head and tail,
    // which can slice through a path on either side of the seam. Drop the entire seam record.
    for record in complete_prefix.split_terminator('\0') {
        if record.contains("...[truncated ") {
            truncated = true;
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
    max_bytes: usize,
) -> UntrackedScanResult {
    let (files, incomplete_reason) =
        parse_nul_path_records(out, "git ls-files", "untracked files", max_bytes);
    UntrackedScanResult {
        files,
        incomplete_reason,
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
    let out = run_git(
        repo_root,
        &args,
        remaining_timeout_ms(deadline, 3_000),
        MAX_UNTRACKED_OUTPUT_BYTES,
    )
    .await;
    parse_untracked_ls_files_output(&out, MAX_UNTRACKED_OUTPUT_BYTES)
}

pub(crate) struct ChangedRepoFiles {
    pub files: Vec<String>,
    pub incomplete_reason: Option<String>,
}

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
        return Err(
            "Error: repository has no HEAD commit yet; use --staged to inspect staged changes before the first commit."
                .to_string(),
        );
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
    let (diff_out, untracked) = tokio::join!(diff_fut, untracked_fut);
    if !git_ok(&diff_out) {
        return Err(format_git_failure("git diff", &diff_out));
    }

    let (diff_paths, diff_incomplete) = parse_nul_path_records(
        &diff_out,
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

struct RawGitOutput {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
    timed_out: bool,
    error: Option<String>,
}

async fn read_capped_bytes<R: AsyncReadExt + Unpin>(
    mut reader: R,
    max_bytes: usize,
    sink: Arc<Mutex<Vec<u8>>>,
) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut guard = sink.lock();
                if guard.len() < max_bytes {
                    let keep = (max_bytes - guard.len()).min(n);
                    guard.extend_from_slice(&buf[..keep]);
                }
            }
        }
    }
}

fn spawn_pipe_reader<R: AsyncReadExt + Unpin + Send + 'static>(
    pipe: Option<R>,
    max_bytes: usize,
) -> (JoinHandle<()>, Arc<Mutex<Vec<u8>>>) {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&buf);
    let handle = tokio::spawn(async move {
        if let Some(p) = pipe {
            read_capped_bytes(p, max_bytes, sink).await;
        }
    });
    (handle, buf)
}

async fn finish_pipe_reader(
    mut handle: JoinHandle<()>,
    buf: Arc<Mutex<Vec<u8>>>,
    window: Duration,
) -> Vec<u8> {
    if tokio::time::timeout(window, &mut handle).await.is_err() {
        handle.abort();
    }
    std::mem::take(&mut *buf.lock())
}

async fn run_git_raw_bytes(
    cwd: &Path,
    sub_args: &[&str],
    timeout_ms: u64,
    max_output_bytes: usize,
) -> RawGitOutput {
    let mut cmd = hardened_git_command(cwd, sub_args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let err_out = |e: std::io::Error| RawGitOutput {
        exit_code: None,
        stdout: Vec::new(),
        stderr: String::new(),
        timed_out: false,
        error: Some(e.to_string()),
    };

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return err_out(e),
    };

    let (stdout_task, stdout_buf) = spawn_pipe_reader(child.stdout.take(), max_output_bytes);
    let (stderr_task, stderr_buf) = spawn_pipe_reader(child.stderr.take(), 16 * 1024);

    let wait_res =
        tokio::time::timeout(Duration::from_millis(timeout_ms.max(50)), child.wait()).await;
    let (exit_code, timed_out) = match wait_res {
        Ok(Ok(status)) => (status.code(), false),
        Ok(Err(e)) => {
            stdout_task.abort();
            stderr_task.abort();
            return err_out(e);
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
            (None, true)
        }
    };

    let drain_window = Duration::from_millis(400);
    let stdout = finish_pipe_reader(stdout_task, stdout_buf, drain_window).await;
    let stderr_bytes = finish_pipe_reader(stderr_task, stderr_buf, drain_window).await;
    RawGitOutput {
        exit_code,
        stdout,
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        timed_out,
        error: None,
    }
}

pub(super) async fn fetch_git_blob(
    repo_root: &Path,
    spec: &str,
    deadline: Instant,
) -> Result<Option<String>, String> {
    let args = ["show", "--no-ext-diff", "--no-textconv", spec];
    let out = run_git_raw_bytes(
        repo_root,
        &args,
        remaining_timeout_ms(deadline, GIT_SHOW_TIMEOUT_MS),
        MAX_AST_FILE_BYTES + 1,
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
