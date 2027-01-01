//! Concurrent, hardened read-only Git summary collection for SessionStart snapshots.

use crate::sanitize::sanitize_snapshot_text;
use agyrs_core::budget::slice_safe_chars;
use agyrs_core::git::{
    build_hardened_git_args, hardened_git_env_for_dir, read_bounded_utf8_file,
    resolve_git_dirs_from_entry,
};
use agyrs_core::paths::{
    DEFAULT_IGNORE_DIRS, canonicalize_best_effort, find_git_root, normalize_lexical,
};
use agyrs_core::process::{ExecOutput, exec_binary_async};
use std::path::{Component, Path, PathBuf};

const STATUS_MAX_OUTPUT_BYTES: usize = 32_768;
const LOG_MAX_OUTPUT_BYTES: usize = 8_192;
const REV_PARSE_MAX_OUTPUT_BYTES: usize = 256;
const DIFF_MAX_OUTPUT_BYTES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedBranchHeader {
    pub branch: String,
    pub is_unborn: bool,
    pub tracking: Option<String>,
}

struct ParsedGitStatus {
    branch: String,
    is_unborn: bool,
    tracking: Option<String>,
    status_lines: Vec<String>,
    truncated: bool,
}

fn find_git_entry_normalized(norm_ws: &Path) -> Option<PathBuf> {
    find_git_root(norm_ws).map(|root| root.join(".git"))
}

fn read_branch_from_git_entry(git_entry: &Path) -> Option<String> {
    let dirs = resolve_git_dirs_from_entry(git_entry)?;
    let head_raw = read_bounded_utf8_file(&dirs.git_dir.join("HEAD"), 8_192)?;
    let trimmed = head_raw.trim();
    if let Some(after_ref) = trimmed.strip_prefix("ref:") {
        let ref_target = after_ref.trim();
        if let Some(branch) = ref_target.strip_prefix("refs/heads/") {
            let clean = sanitize_snapshot_text(branch, Some(120));
            return Some(if clean.is_empty() {
                "HEAD".to_string()
            } else {
                clean
            });
        }
    }
    Some("HEAD".to_string())
}

fn resolve_nested_repo_info(
    workspace_dir: &Path,
    norm_ws: &Path,
    git_entry: &Path,
) -> (usize, String, PathBuf) {
    if git_entry.parent() == Some(norm_ws) {
        return (0, String::new(), git_entry.to_path_buf());
    }
    let real_ws = canonicalize_best_effort(workspace_dir);
    let Some(real_entry) = find_git_entry_normalized(&real_ws) else {
        return (0, String::new(), git_entry.to_path_buf());
    };
    let Some(repo_root) = real_entry.parent() else {
        return (0, String::new(), real_entry);
    };
    let Ok(rel) = real_ws.strip_prefix(repo_root) else {
        return (0, String::new(), real_entry);
    };
    let segs: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let depth = segs.len();
    (depth, segs.join("/"), real_entry)
}

fn extract_tracking_bracket(right_of_dots: &str) -> Option<String> {
    let open = right_of_dots.find('[')?;
    let rest = &right_of_dots[open + 1..];
    let close = rest.find(']')?;
    let clean = sanitize_snapshot_text(&rest[..close], Some(60));
    if clean.is_empty() { None } else { Some(clean) }
}

pub(crate) fn parse_porcelain_branch_header(header_line: &str) -> ParsedBranchHeader {
    let raw_body = header_line.strip_prefix("## ").unwrap_or(header_line);
    let body = sanitize_snapshot_text(raw_body, None);

    let unborn_rest = body
        .strip_prefix("No commits yet on ")
        .or_else(|| body.strip_prefix("Initial commit on "));
    if let Some(rest) = unborn_rest {
        let left = rest.split("...").next().unwrap_or("");
        let branch = sanitize_snapshot_text(left, Some(120));
        return ParsedBranchHeader {
            branch: if branch.is_empty() {
                "HEAD".to_string()
            } else {
                branch
            },
            is_unborn: true,
            tracking: None,
        };
    }

    if body.eq_ignore_ascii_case("HEAD (no branch)") || body.eq_ignore_ascii_case("HEAD(no branch)")
    {
        return ParsedBranchHeader {
            branch: "HEAD".to_string(),
            is_unborn: false,
            tracking: None,
        };
    }

    if let Some((left, right)) = body.split_once("...") {
        let branch = sanitize_snapshot_text(left, Some(120));
        return ParsedBranchHeader {
            branch: if branch.is_empty() {
                "HEAD".to_string()
            } else {
                branch
            },
            is_unborn: false,
            tracking: extract_tracking_bracket(right),
        };
    }

    let branch = sanitize_snapshot_text(&body, Some(120));
    ParsedBranchHeader {
        branch: if branch.is_empty() {
            "HEAD".to_string()
        } else {
            branch
        },
        is_unborn: false,
        tracking: None,
    }
}

/// Rewrites one `git status --porcelain=v1` line of a nested workspace so its path(s) are
/// relative to the workspace rather than the repository root. Returns `None` when git reports
/// the workspace itself (or an ancestor) as an untracked/ignored directory.
pub(crate) fn to_workspace_relative_status_line(
    line: &str,
    nesting_depth: usize,
    workspace_rel_prefix: &str,
) -> Option<String> {
    if nesting_depth == 0
        || line.len() < 4
        || !line.is_char_boundary(2)
        || !line.is_char_boundary(3)
    {
        return Some(line.to_string());
    }

    let ws_segs: Vec<&str> = workspace_rel_prefix
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut contains_workspace = false;
    let mut strip_path = |p: &str| -> String {
        let (quoted, inner) = match p.strip_prefix('"') {
            Some(rest) => (true, rest),
            None => (false, p),
        };
        let segs: Vec<&str> = inner.split('/').collect();
        let last = segs.last().copied().unwrap_or("");
        let is_dir_entry = last.is_empty() || last == "\"";
        let name_count = if is_dir_entry {
            segs.len().saturating_sub(1)
        } else {
            segs.len()
        };
        let matches_ws_prefix = |count: usize| -> bool {
            ws_segs.is_empty()
                || (ws_segs.len() >= count
                    && segs[..count]
                        .iter()
                        .zip(&ws_segs[..count])
                        .all(|(a, b)| a.eq_ignore_ascii_case(b)))
        };
        if name_count <= nesting_depth {
            if is_dir_entry && matches_ws_prefix(name_count) {
                contains_workspace = true;
            }
            return p.to_string();
        }
        if !matches_ws_prefix(nesting_depth) {
            return p.to_string();
        }
        let joined = segs[nesting_depth..].join("/");
        if quoted {
            format!("\"{joined}")
        } else {
            joined
        }
    };

    let code = &line[..2];
    let prefix = &line[..3];
    let raw_body = &line[3..];
    let is_rename_or_copy = code.starts_with('R') || code.starts_with('C');
    let rest = if is_rename_or_copy {
        raw_body
            .split(" -> ")
            .map(&mut strip_path)
            .collect::<Vec<_>>()
            .join(" -> ")
    } else {
        strip_path(raw_body)
    };

    if contains_workspace && matches!(code, "??" | "!!") {
        return None;
    }
    Some(format!("{prefix}{rest}"))
}

fn is_ignored_untracked_line(trimmed: &str) -> bool {
    let Some(raw_path) = trimmed.strip_prefix("?? ") else {
        return false;
    };
    let unquoted = raw_path.strip_prefix('"').unwrap_or(raw_path);
    let top_seg = unquoted
        .split('/')
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    !top_seg.is_empty()
        && DEFAULT_IGNORE_DIRS
            .iter()
            .any(|d| d.eq_ignore_ascii_case(top_seg))
}

fn is_head_tail_truncation_marker(line: &str) -> bool {
    line.strip_prefix("...[truncated ")
        .and_then(|rest| rest.strip_suffix(" bytes]..."))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Splits capped `exec_binary_async` stdout into complete lines, removing any `HeadTailBuffer`
/// truncation marker along with its immediately adjacent seam lines that may have been cut
/// mid-line. Returns `(complete_lines, was_truncated)`.
fn extract_complete_capped_lines(stdout: &str, max_output_bytes: usize) -> (Vec<String>, bool) {
    let raw_lines: Vec<&str> = stdout
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut skip = vec![false; raw_lines.len()];
    let mut saw_marker = false;

    for (idx, line) in raw_lines.iter().enumerate() {
        if is_head_tail_truncation_marker(line) {
            saw_marker = true;
            skip[idx] = true;
            if idx > 0 {
                skip[idx - 1] = true;
            }
            if idx + 1 < raw_lines.len() {
                skip[idx + 1] = true;
            }
        }
    }

    let truncated = saw_marker || stdout.len() >= max_output_bytes;
    if truncated
        && !stdout.ends_with('\n')
        && let Some(last) = skip.last_mut()
    {
        *last = true;
    }

    let lines = raw_lines
        .into_iter()
        .zip(skip)
        .filter(|(_, drop)| !*drop)
        .map(|(line, _)| line.to_string())
        .collect();
    (lines, truncated)
}

fn parse_git_log_lines(stdout: &str, max_output_bytes: usize) -> Vec<String> {
    let (lines, _) = extract_complete_capped_lines(stdout, max_output_bytes);
    lines
        .into_iter()
        .map(|l| sanitize_snapshot_text(&l, None))
        .filter(|l| !l.is_empty())
        .collect()
}

fn parse_git_status_output(
    status_res: &ExecOutput,
    max_output_bytes: usize,
    effective_git_entry: Option<&Path>,
    nesting_depth: usize,
    workspace_rel_prefix: &str,
    head_confirmed_missing: bool,
) -> Option<ParsedGitStatus> {
    let (mut raw_lines, truncated) =
        extract_complete_capped_lines(&status_res.stdout, max_output_bytes);

    let (branch, is_unborn, tracking) =
        if let Some(header_idx) = raw_lines.iter().position(|l| l.starts_with("## ")) {
            let header = raw_lines.remove(header_idx);
            let parsed = parse_porcelain_branch_header(&header);
            (parsed.branch, parsed.is_unborn, parsed.tracking)
        } else {
            let fallback = effective_git_entry
                .and_then(read_branch_from_git_entry)
                .unwrap_or_else(|| "HEAD".to_string());
            (fallback, false, None)
        };

    if nesting_depth > 0 {
        let rel_lines: Vec<Option<String>> = raw_lines
            .iter()
            .map(|l| to_workspace_relative_status_line(l, nesting_depth, workspace_rel_prefix))
            .collect();
        let workspace_reported_untracked = rel_lines.iter().any(Option::is_none);
        let has_tracked_change = rel_lines.iter().any(|opt| {
            opt.as_deref().is_some_and(|l| {
                !l.trim().is_empty() && !l.starts_with("?? ") && !l.starts_with("!! ")
            })
        });
        if (head_confirmed_missing || workspace_reported_untracked) && !has_tracked_change {
            return None;
        }
        raw_lines = rel_lines.into_iter().flatten().collect();
    }

    // Keep filtered untracked entries until rendering so they cannot imply a clean tree.
    raw_lines.retain(|line| !line.trim().is_empty());

    Some(ParsedGitStatus {
        branch,
        is_unborn,
        tracking,
        status_lines: raw_lines,
        truncated,
    })
}

const MAX_WORKING_TREE_CHARS: usize = 520;
const MAX_STATUS_ITEMS: usize = 16;

fn format_status_group(
    label: &str,
    items: &[&str],
    truncated: bool,
    max_chars: usize,
    max_items: usize,
) -> String {
    let count_label = if truncated {
        format!("{}+", items.len())
    } else {
        items.len().to_string()
    };
    let prefix = format!("{label} ({count_label}): ");

    let mut shown: Vec<String> = Vec::new();
    let mut current_chars = prefix.chars().count();

    for (i, &raw_line) in items.iter().take(max_items).enumerate() {
        let clean = sanitize_snapshot_text(raw_line, None);
        if clean.is_empty() {
            continue;
        }
        let item = if clean.chars().count() > 100 {
            format!("{}...", slice_safe_chars(&clean, 97))
        } else {
            clean
        };
        let sep_chars = if shown.is_empty() { 0 } else { 2 };
        let remaining_after = items.len().saturating_sub(i + 1);
        let more_reserve = if remaining_after > 0 || truncated {
            let plus = if truncated { "+" } else { "" };
            format!(" (+{remaining_after}{plus} more)").len()
        } else {
            0
        };
        let item_chars = item.chars().count();
        if !shown.is_empty() && current_chars + sep_chars + item_chars + more_reserve > max_chars {
            break;
        }
        shown.push(item);
        current_chars += sep_chars + item_chars;
    }

    let more = if shown.len() < items.len() {
        let rem = items.len() - shown.len();
        let plus = if truncated { "+" } else { "" };
        format!(" (+{rem}{plus} more)")
    } else if truncated {
        " (+more)".to_string()
    } else {
        String::new()
    };

    format!("{prefix}{}{more}", shown.join(", "))
}

#[cfg(test)]
pub(crate) fn format_working_tree_status_line(status_lines: &[String], truncated: bool) -> String {
    format_working_tree_status_line_with_omitted(status_lines, truncated, false)
}

pub(crate) fn format_working_tree_status_line_with_omitted(
    status_lines: &[String],
    truncated: bool,
    untracked_omitted: bool,
) -> String {
    if status_lines.is_empty() {
        return match (truncated, untracked_omitted) {
            (true, true) => {
                "Working tree: unknown (tracked output truncated, untracked omitted due to timeout)"
                    .to_string()
            }
            (false, true) => {
                "Working tree: clean (tracked only; untracked omitted due to timeout)".to_string()
            }
            (true, false) => "Working tree: dirty (git status output truncated)".to_string(),
            (false, false) => "Working tree: clean".to_string(),
        };
    }

    let mut modified: Vec<&str> = Vec::new();
    let mut untracked: Vec<&str> = Vec::new();
    let mut filtered = false;
    for line in status_lines {
        if is_ignored_untracked_line(line.trim()) {
            filtered = true;
        } else if let Some(path) = line.strip_prefix("?? ") {
            untracked.push(path);
        } else {
            modified.push(line.as_str());
        }
    }

    let suffix = if untracked_omitted {
        " | Untracked: omitted (timeout)"
    } else if filtered {
        " | Some untracked entries filtered"
    } else {
        ""
    };
    let base = match (modified.is_empty(), untracked.is_empty()) {
        (true, true) => {
            return if truncated {
                "Working tree: dirty (untracked entries filtered, output truncated)".to_owned()
            } else {
                "Working tree: dirty (untracked entries filtered)".to_owned()
            };
        }
        (false, true) => format_status_group(
            "Modified",
            &modified,
            truncated,
            MAX_WORKING_TREE_CHARS,
            MAX_STATUS_ITEMS,
        ),
        (true, false) => format_status_group(
            "Untracked",
            &untracked,
            truncated,
            MAX_WORKING_TREE_CHARS,
            MAX_STATUS_ITEMS,
        ),
        (false, false) => {
            const SEP: &str = " | ";
            let avail = MAX_WORKING_TREE_CHARS.saturating_sub(SEP.len());
            let mod_full =
                format_status_group("Modified", &modified, truncated, avail, MAX_STATUS_ITEMS);
            let unt_full =
                format_status_group("Untracked", &untracked, truncated, avail, MAX_STATUS_ITEMS);
            let mod_len = mod_full.chars().count();
            let unt_len = unt_full.chars().count();
            if mod_len + unt_len <= avail {
                return format!("{mod_full}{SEP}{unt_full}{suffix}");
            }

            let mod_share = (avail * 60) / 100;
            let unt_share = avail.saturating_sub(mod_share);
            let (mod_budget, unt_budget) = if mod_len <= mod_share {
                (mod_len, avail.saturating_sub(mod_len))
            } else if unt_len <= unt_share {
                (avail.saturating_sub(unt_len), unt_len)
            } else {
                (mod_share, unt_share)
            };

            let mod_part = if mod_len <= mod_budget {
                mod_full
            } else {
                format_status_group(
                    "Modified",
                    &modified,
                    truncated,
                    mod_budget,
                    MAX_STATUS_ITEMS,
                )
            };
            let unt_part = if unt_len <= unt_budget {
                unt_full
            } else {
                format_status_group(
                    "Untracked",
                    &untracked,
                    truncated,
                    unt_budget,
                    MAX_STATUS_ITEMS,
                )
            };
            format!("{mod_part}{SEP}{unt_part}")
        }
    };
    format!("{base}{suffix}")
}

fn build_status_args(is_nested: bool, untracked_no: bool) -> Vec<String> {
    let mut sub = vec!["status", "--porcelain=v1", "-b"];
    sub.push(if untracked_no { "-uno" } else { "-unormal" });
    if is_nested {
        sub.push("--");
        sub.push(".");
    }
    build_hardened_git_args(&sub)
}

fn compute_uno_fallback_timeout_ms(timeout_ms: u64) -> Option<u64> {
    let ms = (timeout_ms / 3).min(500);
    (ms >= 50).then_some(ms)
}

fn build_diff_shortstat_args(with_head: bool, is_nested: bool) -> Vec<String> {
    let mut sub = vec!["diff", "--no-ext-diff", "--no-textconv", "--shortstat"];
    if with_head {
        sub.push("HEAD");
    }
    if is_nested {
        sub.push("--");
        sub.push(".");
    }
    build_hardened_git_args(&sub)
}

async fn run_diff_shortstat(
    workspace_dir: &Path,
    with_head: bool,
    is_nested: bool,
    budget_ms: u64,
    git_env_slice: &[(&str, &str)],
) -> ExecOutput {
    let args = build_diff_shortstat_args(with_head, is_nested);
    exec_binary_async(
        "git",
        &args,
        workspace_dir,
        budget_ms,
        DIFF_MAX_OUTPUT_BYTES,
        git_env_slice,
    )
    .await
}

async fn collect_diff_shortstat(
    workspace_dir: &Path,
    is_nested: bool,
    is_unborn: bool,
    started: std::time::Instant,
    timeout_ms: u64,
    git_env_slice: &[(&str, &str)],
) -> Option<String> {
    let remaining = || -> u64 {
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        timeout_ms.saturating_sub(elapsed_ms)
    };

    let rem = remaining();
    if rem < 50 {
        return None;
    }

    let res = if is_unborn {
        run_diff_shortstat(workspace_dir, false, is_nested, rem, git_env_slice).await
    } else {
        let head_res = run_diff_shortstat(workspace_dir, true, is_nested, rem, git_env_slice).await;
        if head_res.error.is_none() && !head_res.timed_out && head_res.exit_code == Some(0) {
            head_res
        } else if !head_res.timed_out && head_res.error.is_none() {
            let rem_fallback = remaining();
            if rem_fallback < 50 {
                return None;
            }
            run_diff_shortstat(workspace_dir, false, is_nested, rem_fallback, git_env_slice).await
        } else {
            return None;
        }
    };

    if res.error.is_some() || res.timed_out || res.exit_code != Some(0) {
        return None;
    }
    let stat = sanitize_snapshot_text(&res.stdout, Some(160));
    (!stat.is_empty()).then_some(stat)
}

pub(crate) async fn collect_git_summary(workspace_dir: &Path, timeout_ms: u64) -> Option<String> {
    let has_explicit_git_env = std::env::var_os("GIT_DIR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("GIT_WORK_TREE").is_some_and(|v| !v.is_empty());

    let (nesting_depth, workspace_rel_prefix, effective_git_entry) = if has_explicit_git_env {
        (0usize, String::new(), None)
    } else {
        let norm_ws = normalize_lexical(workspace_dir);
        let git_entry = find_git_entry_normalized(&norm_ws)?;
        let (depth, ws_prefix, effective) =
            resolve_nested_repo_info(workspace_dir, &norm_ws, &git_entry);
        (depth, ws_prefix, Some(effective))
    };
    let started = std::time::Instant::now();
    let is_nested = nesting_depth > 0;

    let status_args = build_status_args(is_nested, false);
    let log_args = if is_nested {
        build_hardened_git_args(&[
            "log",
            "-n",
            "3",
            "--oneline",
            "--no-decorate",
            "--no-show-signature",
            "--",
            ".",
        ])
    } else {
        build_hardened_git_args(&[
            "log",
            "-n",
            "3",
            "--oneline",
            "--no-decorate",
            "--no-show-signature",
        ])
    };
    let rev_parse_args = build_hardened_git_args(&["rev-parse", "--verify", "--quiet", "HEAD:./"]);

    let git_env_owned = hardened_git_env_for_dir(workspace_dir);
    let git_env: Vec<(&str, &str)> = git_env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let git_env_slice = git_env.as_slice();

    let status_fut = exec_binary_async(
        "git",
        &status_args,
        workspace_dir,
        timeout_ms,
        STATUS_MAX_OUTPUT_BYTES,
        git_env_slice,
    );
    let log_fut = exec_binary_async(
        "git",
        &log_args,
        workspace_dir,
        timeout_ms,
        LOG_MAX_OUTPUT_BYTES,
        git_env_slice,
    );
    let head_tree_fut = async {
        if is_nested {
            Some(
                exec_binary_async(
                    "git",
                    &rev_parse_args,
                    workspace_dir,
                    timeout_ms,
                    REV_PARSE_MAX_OUTPUT_BYTES,
                    git_env_slice,
                )
                .await,
            )
        } else {
            None
        }
    };

    let (mut status_res, log_res, head_tree_res) = tokio::join!(status_fut, log_fut, head_tree_fut);

    let mut untracked_omitted = false;
    if status_res.timed_out
        && let Some(fallback_ms) = compute_uno_fallback_timeout_ms(timeout_ms)
    {
        let uno_args = build_status_args(is_nested, true);
        let uno_res = exec_binary_async(
            "git",
            &uno_args,
            workspace_dir,
            fallback_ms,
            STATUS_MAX_OUTPUT_BYTES,
            git_env_slice,
        )
        .await;
        if uno_res.error.is_none() && !uno_res.timed_out && uno_res.exit_code == Some(0) {
            status_res = uno_res;
            untracked_omitted = true;
        }
    }

    let status_ok =
        status_res.error.is_none() && !status_res.timed_out && status_res.exit_code == Some(0);
    let log_ok = log_res.error.is_none() && !log_res.timed_out && log_res.exit_code == Some(0);
    let head_confirmed_missing = head_tree_res.as_ref().is_some_and(|r| {
        r.error.is_none() && !r.timed_out && r.exit_code.is_some_and(|code| code != 0)
    });

    let fallback_branch = if !status_ok {
        effective_git_entry
            .as_deref()
            .and_then(read_branch_from_git_entry)
    } else {
        None
    };

    let ownership_refused = !status_ok
        && status_res.stderr.lines().any(|line| {
            line.starts_with("fatal: detected dubious ownership in repository")
                || line
                    .trim_start()
                    .starts_with("git config --global --add safe.directory ")
        });
    if !status_ok
        && !log_ok
        && !((status_res.timed_out || ownership_refused) && fallback_branch.is_some())
    {
        return None;
    }
    if is_nested && !status_ok && head_confirmed_missing && !ownership_refused {
        return None;
    }

    let (branch, is_unborn, tracking, status_lines, status_truncated) = if status_ok {
        let parsed = parse_git_status_output(
            &status_res,
            STATUS_MAX_OUTPUT_BYTES,
            effective_git_entry.as_deref(),
            nesting_depth,
            &workspace_rel_prefix,
            head_confirmed_missing,
        )?;
        (
            parsed.branch,
            parsed.is_unborn,
            parsed.tracking,
            parsed.status_lines,
            parsed.truncated,
        )
    } else {
        (
            fallback_branch.unwrap_or_else(|| "HEAD".to_string()),
            false,
            None,
            Vec::new(),
            false,
        )
    };

    let mut log_lines = if log_ok {
        parse_git_log_lines(&log_res.stdout, LOG_MAX_OUTPUT_BYTES)
    } else {
        Vec::new()
    };

    if is_nested && log_ok && log_res.stdout.trim().is_empty() {
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let remaining_ms = timeout_ms.saturating_sub(elapsed_ms);
        if remaining_ms >= 50 {
            let repo_log_args = build_hardened_git_args(&[
                "log",
                "-n",
                "3",
                "--oneline",
                "--no-decorate",
                "--no-show-signature",
            ]);
            let fallback_res = exec_binary_async(
                "git",
                &repo_log_args,
                workspace_dir,
                remaining_ms,
                LOG_MAX_OUTPUT_BYTES,
                git_env_slice,
            )
            .await;
            let fallback_ok = fallback_res.error.is_none()
                && !fallback_res.timed_out
                && fallback_res.exit_code == Some(0);
            if fallback_ok {
                log_lines = parse_git_log_lines(&fallback_res.stdout, LOG_MAX_OUTPUT_BYTES);
            }
        }
    }

    let safe_branch = if branch.is_empty() {
        "HEAD"
    } else {
        branch.as_str()
    };

    let mut branch_notes: Vec<String> = Vec::new();
    if is_unborn {
        branch_notes.push("unborn, no commits yet".to_string());
    }
    if let Some(track) = tracking {
        branch_notes.push(track);
    }
    if is_nested {
        let up = vec![".."; nesting_depth].join("/");
        branch_notes.push(format!("repo root: {up}"));
    }

    let header_line = if branch_notes.is_empty() {
        format!("Git: branch `{safe_branch}`")
    } else {
        format!("Git: branch `{safe_branch}` ({})", branch_notes.join("; "))
    };

    let mut parts = vec![header_line];
    if !status_ok {
        parts.push(if ownership_refused {
            "Working tree: unknown (Git refused dubious ownership; review the repository owner and Git safe.directory setting)".to_string()
        } else if status_res.timed_out {
            "Working tree: unknown (git status timed out)".to_string()
        } else {
            "Working tree: unknown (git status failed)".to_string()
        });
    } else {
        parts.push(format_working_tree_status_line_with_omitted(
            &status_lines,
            status_truncated,
            untracked_omitted,
        ));
    }

    if !log_lines.is_empty() {
        let formatted: Vec<String> = log_lines
            .iter()
            .map(|l| format!("  - {}", slice_safe_chars(l, 72)))
            .collect();
        parts.push(format!("Recent commits:\n{}", formatted.join("\n")));
    }

    let has_tracked_changes =
        status_ok && (status_truncated || status_lines.iter().any(|l| !l.starts_with("?? ")));
    if has_tracked_changes
        && let Some(diff_stat) = collect_diff_shortstat(
            workspace_dir,
            is_nested,
            is_unborn,
            started,
            timeout_ms,
            git_env_slice,
        )
        .await
    {
        parts.push(format!("Diff: {diff_stat}"));
    }

    Some(parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_branch_headers_including_ahead_behind() {
        assert_eq!(
            parse_porcelain_branch_header("## main...origin/main [ahead 2, behind 1]"),
            ParsedBranchHeader {
                branch: "main".to_string(),
                is_unborn: false,
                tracking: Some("ahead 2, behind 1".to_string()),
            }
        );
        assert_eq!(
            parse_porcelain_branch_header("## No commits yet on main...origin/main"),
            ParsedBranchHeader {
                branch: "main".to_string(),
                is_unborn: true,
                tracking: None,
            }
        );
        assert_eq!(
            parse_porcelain_branch_header("## HEAD (no branch)"),
            ParsedBranchHeader {
                branch: "HEAD".to_string(),
                is_unborn: false,
                tracking: None,
            }
        );
    }

    #[test]
    fn rewrites_nested_porcelain_paths_safely() {
        assert_eq!(
            to_workspace_relative_status_line(" M packages/app/src/a.ts", 2, "packages/app"),
            Some(" M src/a.ts".to_string())
        );
        assert_eq!(
            to_workspace_relative_status_line(
                "R  packages/app/old.ts -> packages/app/new.ts",
                2,
                "packages/app"
            ),
            Some("R  old.ts -> new.ts".to_string())
        );
        // Cross-package rename must preserve the outside source prefix instead of fabricating auth.ts -> auth.ts.
        assert_eq!(
            to_workspace_relative_status_line(
                "R  packages/shared/auth.ts -> packages/web/auth.ts",
                2,
                "packages/web"
            ),
            Some("R  packages/shared/auth.ts -> auth.ts".to_string())
        );
        assert_eq!(
            to_workspace_relative_status_line("?? packages/app/", 2, "packages/app"),
            None
        );
    }

    #[test]
    fn formats_modified_and_untracked_status_separately() {
        assert_eq!(
            format_working_tree_status_line(&[], false),
            "Working tree: clean"
        );
        assert_eq!(
            format_working_tree_status_line(&[], true),
            "Working tree: dirty (git status output truncated)"
        );
        let filtered = vec!["?? .vscode/".to_owned(), "?? vendor/".to_owned()];
        assert_eq!(
            format_working_tree_status_line(&filtered, false),
            "Working tree: dirty (untracked entries filtered)"
        );
        let mut mixed = filtered;
        mixed.push(" M src/a.rs".to_owned());
        assert_eq!(
            format_working_tree_status_line(&mixed, false),
            "Modified (1): M src/a.rs | Some untracked entries filtered"
        );

        let modified_only: Vec<String> = vec![
            " M src/a.rs".to_string(),
            "A  src/b.rs".to_string(),
            "D  src/c.rs".to_string(),
            "R  src/old.rs -> src/new.rs".to_string(),
        ];
        assert_eq!(
            format_working_tree_status_line(&modified_only, false),
            "Modified (4): M src/a.rs, A src/b.rs, D src/c.rs, R src/old.rs -> src/new.rs"
        );

        let untracked_only: Vec<String> =
            vec!["?? Cargo.lock".to_string(), "?? 体检报告/".to_string()];
        assert_eq!(
            format_working_tree_status_line(&untracked_only, false),
            "Untracked (2): Cargo.lock, 体检报告/"
        );

        let both: Vec<String> = vec![
            " M a.rs".to_string(),
            " M b.rs".to_string(),
            "?? Cargo.lock".to_string(),
        ];
        assert_eq!(
            format_working_tree_status_line(&both, false),
            "Modified (2): M a.rs, M b.rs | Untracked (1): Cargo.lock"
        );

        let mut large: Vec<String> = (0..20)
            .map(|i| format!(" M crates/pkg/src/modified_file_{i:02}.rs"))
            .collect();
        for i in 0..20 {
            large.push(format!("?? crates/pkg/src/untracked_file_{i:02}.rs"));
        }
        let compact = format_working_tree_status_line(&large, false);
        assert!(compact.contains("Modified (20):"), "{compact}");
        assert!(compact.contains(" | Untracked (20):"), "{compact}");
        assert!(compact.contains("more)"), "{compact}");
        assert!(
            compact.chars().count() <= MAX_WORKING_TREE_CHARS + 40,
            "unexpectedly long status line ({} chars): {compact}",
            compact.chars().count()
        );
    }

    #[test]
    fn parse_git_status_and_log_strip_head_tail_truncation_markers_and_seam_fragments() {
        let status_out = ExecOutput {
            exit_code: Some(0),
            stdout: "## main\n M src/ok.rs\n?? dir/cut_he\n...[truncated 4096 bytes]...\nut_tail.rs\n?? dir/tail_ok.rs\n".to_string(),
            stderr: String::new(),
            timed_out: false,
            error: None,
        };
        let parsed =
            parse_git_status_output(&status_out, STATUS_MAX_OUTPUT_BYTES, None, 0, "", false)
                .expect("parsed status");
        assert_eq!(parsed.branch, "main");
        assert!(
            parsed.truncated,
            "HeadTailBuffer marker must mark status as truncated even below byte cap"
        );
        assert_eq!(
            parsed.status_lines,
            vec![" M src/ok.rs".to_string(), "?? dir/tail_ok.rs".to_string()]
        );
        let formatted = format_working_tree_status_line(&parsed.status_lines, parsed.truncated);
        assert!(
            formatted.contains("Modified (1+): M src/ok.rs"),
            "{formatted}"
        );
        assert!(
            formatted.contains("Untracked (1+): dir/tail_ok.rs"),
            "{formatted}"
        );
        assert!(!formatted.contains("truncated"), "{formatted}");
        assert!(!formatted.contains("ut_tail"), "{formatted}");
        assert!(!formatted.contains("cut_he"), "{formatted}");

        // Nested workspace with marker must strip seam fragments before prefix rewriting.
        let nested_out = ExecOutput {
            exit_code: Some(0),
            stdout: "## main\n M packages/app/src/ok.ts\n?? packages/app/cut_he\n...[truncated 2048 bytes]...\nut_tail.ts\n?? packages/app/src/end.ts\n".to_string(),
            stderr: String::new(),
            timed_out: false,
            error: None,
        };
        let nested_parsed = parse_git_status_output(
            &nested_out,
            STATUS_MAX_OUTPUT_BYTES,
            None,
            2,
            "packages/app",
            false,
        )
        .expect("nested parsed status");
        assert!(nested_parsed.truncated);
        assert_eq!(
            nested_parsed.status_lines,
            vec![" M src/ok.ts".to_string(), "?? src/end.ts".to_string()]
        );

        // Head ending right on '\n' and tail starting on '\n' must preserve both complete neighbors.
        let clean_boundary_out = ExecOutput {
            exit_code: Some(0),
            stdout: "## main\n M a.rs\n\n...[truncated 128 bytes]...\n\n?? b.rs\n".to_string(),
            stderr: String::new(),
            timed_out: false,
            error: None,
        };
        let boundary_parsed = parse_git_status_output(
            &clean_boundary_out,
            STATUS_MAX_OUTPUT_BYTES,
            None,
            0,
            "",
            false,
        )
        .expect("boundary parsed status");
        assert!(boundary_parsed.truncated);
        assert_eq!(
            boundary_parsed.status_lines,
            vec![" M a.rs".to_string(), "?? b.rs".to_string()]
        );

        // Pure byte-cap truncation without marker drops the partial trailing line.
        let head_capped = ExecOutput {
            exit_code: Some(0),
            stdout: "## main\n M complete.rs\n M partial_cut".to_string(),
            stderr: String::new(),
            timed_out: false,
            error: None,
        };
        let cap_len = head_capped.stdout.len();
        let capped_parsed =
            parse_git_status_output(&head_capped, cap_len, None, 0, "", false).expect("capped");
        assert!(capped_parsed.truncated);
        assert_eq!(
            capped_parsed.status_lines,
            vec![" M complete.rs".to_string()]
        );

        // `git log` parsing also strips HeadTailBuffer markers and adjacent seam fragments.
        let log_stdout = "abc1234 feat: first\ndef5678 auto: cut_head\n...[truncated 9000 bytes]...\ncut_tail_garbage\nghi9012 fix: third\n";
        assert_eq!(
            parse_git_log_lines(log_stdout, LOG_MAX_OUTPUT_BYTES),
            vec![
                "abc1234 feat: first".to_string(),
                "ghi9012 fix: third".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn collect_git_summary_filters_nested_log_to_subdir_and_falls_back_when_empty() {
        use std::process::Command;
        use std::sync::atomic::{AtomicU64, Ordering};

        if !crate::require_git_or_skip(
            "collect_git_summary_filters_nested_log_to_subdir_and_falls_back_when_empty",
        ) {
            return;
        }

        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("agyrs-nested-log-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&root).expect("mkdir root");
        let _guard = DirGuard(root.clone());

        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&root)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        };

        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);

        let pkg_a = root.join("packages").join("pkg-a");
        let pkg_b = root.join("packages").join("pkg-b");
        let pkg_c = root.join("packages").join("pkg-c");
        std::fs::create_dir_all(&pkg_a).expect("mkdir pkg-a");
        std::fs::create_dir_all(&pkg_b).expect("mkdir pkg-b");
        std::fs::create_dir_all(&pkg_c).expect("mkdir pkg-c");

        std::fs::write(pkg_a.join("a.rs"), "pub fn a() {}\n").expect("write a.rs");
        run_git(&["add", "packages/pkg-a/a.rs"]);
        run_git(&["commit", "-q", "-m", "feat(pkg-a): init alpha"]);

        for (idx, msg) in [
            "feat(pkg-b): commit 1",
            "fix(pkg-b): commit 2",
            "chore(pkg-b): commit 3",
        ]
        .iter()
        .enumerate()
        {
            std::fs::write(
                pkg_b.join("b.rs"),
                format!("pub fn b() -> usize {{ {idx} }}\n"),
            )
            .expect("write b.rs");
            run_git(&["add", "packages/pkg-b/b.rs"]);
            run_git(&["commit", "-q", "-m", msg]);
        }

        // 1. Subpackage with its own commit history gets subdirectory-scoped `git log -- .`.
        let summary_a = collect_git_summary(&pkg_a, 2_000)
            .await
            .expect("nested summary for pkg-a");
        assert!(summary_a.contains("repo root: ../.."), "{summary_a}");
        assert!(
            summary_a.contains("feat(pkg-a): init alpha"),
            "expected pkg-a commit in nested log: {summary_a}"
        );
        assert!(
            !summary_a.contains("chore(pkg-b): commit 3"),
            "unrelated sibling commits must not displace pkg-a log: {summary_a}"
        );

        // 2. Newly staged subpackage with zero commits in subdir falls back to repo-wide log.
        std::fs::write(pkg_c.join("c.rs"), "pub fn c() {}\n").expect("write c.rs");
        run_git(&["add", "packages/pkg-c/c.rs"]);
        let summary_c = collect_git_summary(&pkg_c, 2_000)
            .await
            .expect("nested summary for newly staged pkg-c");
        assert!(summary_c.contains("A c.rs"), "{summary_c}");
        assert!(
            summary_c.contains("chore(pkg-b): commit 3"),
            "empty subdir log should fall back to repo-wide recent commits: {summary_c}"
        );
    }

    #[test]
    fn uno_fallback_timeout_budget_respects_floor_and_cap() {
        assert_eq!(compute_uno_fallback_timeout_ms(1_500), Some(500));
        assert_eq!(compute_uno_fallback_timeout_ms(3_000), Some(500));
        assert_eq!(compute_uno_fallback_timeout_ms(300), Some(100));
        assert_eq!(compute_uno_fallback_timeout_ms(150), Some(50));
        assert_eq!(compute_uno_fallback_timeout_ms(149), None);
        assert_eq!(compute_uno_fallback_timeout_ms(0), None);
    }

    #[test]
    fn build_status_args_handles_root_and_nested_uno() {
        let root_full = build_status_args(false, false);
        assert!(root_full.ends_with(&[
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "-b".to_string(),
            "-unormal".to_string()
        ]));

        let root_uno = build_status_args(false, true);
        assert!(root_uno.ends_with(&[
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "-b".to_string(),
            "-uno".to_string()
        ]));

        let nested_uno = build_status_args(true, true);
        assert!(nested_uno.ends_with(&[
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "-b".to_string(),
            "-uno".to_string(),
            "--".to_string(),
            ".".to_string()
        ]));
    }

    #[test]
    fn format_working_tree_status_line_marks_omitted_untracked() {
        assert_eq!(
            format_working_tree_status_line_with_omitted(&[], false, true),
            "Working tree: clean (tracked only; untracked omitted due to timeout)"
        );
        assert_eq!(
            format_working_tree_status_line_with_omitted(&[], true, true),
            "Working tree: unknown (tracked output truncated, untracked omitted due to timeout)"
        );
        let modified = vec![" M src/lib.rs".to_string()];
        assert_eq!(
            format_working_tree_status_line_with_omitted(&modified, false, true),
            "Modified (1): M src/lib.rs | Untracked: omitted (timeout)"
        );
    }

    #[tokio::test]
    async fn uno_status_output_parses_tracked_changes_and_omits_untracked() {
        use std::process::Command;
        use std::sync::atomic::{AtomicU64, Ordering};

        if !crate::require_git_or_skip(
            "uno_status_output_parses_tracked_changes_and_omits_untracked",
        ) {
            return;
        }

        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("agyrs-uno-status-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&root).expect("mkdir root");
        let _guard = DirGuard(root.clone());

        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&root)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        };

        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(root.join("tracked.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        run_git(&["add", "tracked.rs"]);
        run_git(&["commit", "-q", "-m", "init"]);

        std::fs::write(root.join("tracked.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
        std::fs::write(root.join("untracked.txt"), "noise\n").unwrap();

        let uno_args = build_status_args(false, true);
        let git_env_owned = hardened_git_env_for_dir(&root);
        let git_env: Vec<(&str, &str)> = git_env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let uno_res = exec_binary_async(
            "git",
            &uno_args,
            &root,
            2_000,
            STATUS_MAX_OUTPUT_BYTES,
            &git_env,
        )
        .await;
        assert_eq!(uno_res.exit_code, Some(0));

        let parsed = parse_git_status_output(&uno_res, STATUS_MAX_OUTPUT_BYTES, None, 0, "", false)
            .expect("parse -uno output");
        assert_eq!(parsed.status_lines, vec![" M tracked.rs".to_string()]);
        let line = format_working_tree_status_line_with_omitted(
            &parsed.status_lines,
            parsed.truncated,
            true,
        );
        assert_eq!(
            line,
            "Modified (1): M tracked.rs | Untracked: omitted (timeout)"
        );
    }

    #[tokio::test]
    async fn collects_diff_shortstat_only_when_tracked_or_staged_dirty() {
        use std::process::Command;

        if !crate::require_git_or_skip("collects_diff_shortstat_only_when_tracked_or_staged_dirty")
        {
            return;
        }
        let temp = std::env::temp_dir().join(format!(
            "agyrs-snap-diff-stat-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp).unwrap();
        struct Guard(PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Guard(temp.clone());

        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&temp)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };

        // 1. Unborn repo: staged + working-tree edit falls back to `git diff --shortstat`.
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(temp.join("a.rs"), "pub fn a() {}\n").unwrap();
        run_git(&["add", "a.rs"]);
        std::fs::write(temp.join("a.rs"), "pub fn a() { let _ = 1; }\n").unwrap();
        let unborn_summary = collect_git_summary(&temp, 2_000)
            .await
            .expect("unborn summary");
        assert!(
            unborn_summary.contains("\nDiff: 1 file changed"),
            "expected Diff fallback on unborn repo: {unborn_summary}"
        );

        // 2. Clean committed repo -> no Diff line.
        run_git(&["add", "a.rs"]);
        run_git(&["commit", "-q", "-m", "init"]);
        let clean_summary = collect_git_summary(&temp, 2_000)
            .await
            .expect("clean summary");
        assert!(
            !clean_summary.contains("Diff:"),
            "clean repo must omit Diff: {clean_summary}"
        );

        // 3. Untracked-only repo -> no Diff line.
        std::fs::write(temp.join("untracked.txt"), "u\n").unwrap();
        let untracked_summary = collect_git_summary(&temp, 2_000)
            .await
            .expect("untracked summary");
        assert!(
            !untracked_summary.contains("Diff:"),
            "untracked-only repo must omit Diff: {untracked_summary}"
        );

        // 4. Tracked modification -> Diff appended at the end of Git summary.
        std::fs::write(temp.join("a.rs"), "pub fn a() { let _ = 42; }\n").unwrap();
        let dirty_summary = collect_git_summary(&temp, 2_000)
            .await
            .expect("dirty summary");
        let last_line = dirty_summary.lines().last().unwrap_or("");
        assert!(
            last_line.starts_with("Diff: 1 file changed"),
            "expected Diff as final line: {dirty_summary}"
        );
    }
}
