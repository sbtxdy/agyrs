//! Read-only hardened `git` query execution for `batch_search`.

use crate::parse::types::{QueryBudget, SearchQuery};
use agyrs_core::git::{exec_hardened_git_async, harden_git_exec_args, validate_readonly_git_args};
use std::path::Path;

const MAX_GIT_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_GIT_TIMEOUT_MS: u64 = 10_000;
const MIN_GIT_TIMEOUT_MS: u64 = 250;

fn is_diff_summary_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--name-only"
            | "--name-status"
            | "--stat"
            | "--numstat"
            | "--shortstat"
            | "--dirstat"
            | "--summary"
            | "--compact-summary"
            | "--raw"
    ) || arg.starts_with("--stat=")
        || arg.starts_with("--dirstat=")
}

fn has_patch_flag(args: &[String]) -> bool {
    args.iter().take_while(|a| a.as_str() != "--").any(|a| {
        matches!(a.as_str(), "-p" | "--patch" | "-u")
            || a.starts_with("-U")
            || a.starts_with("--unified")
    })
}

fn is_line_oriented_git_command(validated_args: &[String]) -> bool {
    let subcmd = validated_args.first().map(String::as_str).unwrap_or("");
    let rest = validated_args.get(1..).unwrap_or(&[]);
    let flags_before_sep = || rest.iter().take_while(|a| a.as_str() != "--");
    match subcmd {
        "grep" | "ls-files" | "branch" | "tag" | "shortlog" | "rev-list" | "ls-tree"
        | "show-ref" | "blame" | "remote" | "worktree" | "check-ignore" | "rev-parse"
        | "describe" | "merge-base" => true,
        "log" => !has_patch_flag(rest),
        "status" => !flags_before_sep().any(|a| matches!(a.as_str(), "-v" | "--verbose")),
        "diff" => !has_patch_flag(rest) && flags_before_sep().any(|a| is_diff_summary_flag(a)),
        "show" => {
            !has_patch_flag(rest)
                && flags_before_sep()
                    .any(|a| is_diff_summary_flag(a) || matches!(a.as_str(), "-s" | "--no-patch"))
        }
        "diff-tree" => !has_patch_flag(rest) && flags_before_sep().any(|a| is_diff_summary_flag(a)),
        "stash" => match rest.first().map(String::as_str) {
            Some("list") => true,
            Some("show") => {
                let tail = rest.get(1..).unwrap_or(&[]);
                !has_patch_flag(tail)
                    && tail
                        .iter()
                        .take_while(|a| a.as_str() != "--")
                        .any(|a| is_diff_summary_flag(a))
            }
            _ => false,
        },
        _ => false,
    }
}

fn apply_git_max_results(out: &str, max_results: usize) -> String {
    let lines: Vec<&str> = out.lines().collect();
    if lines.len() <= max_results {
        return out.to_string();
    }
    let shown = lines[..max_results].join("\n");
    if out.contains("\n...[truncated ") {
        format!(
            "{shown}\n... [truncated: showed {max_results} of {}+ lines]",
            lines.len()
        )
    } else {
        let omitted = lines.len() - max_results;
        format!(
            "{shown}\n... [truncated: showed {max_results} of {} lines ({omitted} omitted)]",
            lines.len()
        )
    }
}

pub async fn run_git_query(
    query: &SearchQuery,
    git_cwd: &Path,
    budget: &QueryBudget,
) -> Result<String, String> {
    if budget.is_cancelled() {
        return Err("Search cancelled.".to_string());
    }
    let validated = validate_readonly_git_args(&query.pattern)?;
    let subcmd = validated.first().map(String::as_str).unwrap_or("");
    let exec_args = harden_git_exec_args(&validated);

    let remaining_ms = budget.remaining_ms();
    if remaining_ms == 0 {
        return Err("git query timed out".to_string());
    }
    let timeout_ms = remaining_ms.clamp(MIN_GIT_TIMEOUT_MS, MAX_GIT_TIMEOUT_MS);

    let res = if let Some(ref cancel) = budget.cancel {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err("Search cancelled.".to_string()),
            out = exec_hardened_git_async(&exec_args, git_cwd, timeout_ms, MAX_GIT_OUTPUT_BYTES) => out,
        }
    } else {
        exec_hardened_git_async(&exec_args, git_cwd, timeout_ms, MAX_GIT_OUTPUT_BYTES).await
    };

    if let Some(err) = res.error {
        return Err(format!("git execution error: {err}"));
    }
    if res.timed_out {
        return Err("git query timed out".to_string());
    }
    if res.exit_code != Some(0) {
        if subcmd == "check-ignore" && res.exit_code == Some(1) && res.stderr.trim().is_empty() {
            let out = res.stdout.trim_end();
            return Ok(if out.is_empty() {
                "(not ignored)".to_string()
            } else if query.has_explicit_max_results() {
                apply_git_max_results(out, query.max_results)
            } else {
                out.to_string()
            });
        }
        if subcmd == "grep"
            && res.exit_code == Some(1)
            && res.stdout.trim().is_empty()
            && res.stderr.trim().is_empty()
        {
            return Ok("(no matches)".to_string());
        }
        let msg = if !res.stderr.trim().is_empty() {
            res.stderr.trim()
        } else {
            res.stdout.trim()
        };
        if !msg.is_empty() {
            return Err(msg.to_string());
        }
        let code_str = res
            .exit_code
            .map_or_else(|| "unknown".to_string(), |c| c.to_string());
        return Err(format!("git exited with code {code_str}"));
    }

    let out = res.stdout.trim_end();
    if out.is_empty() {
        return Ok("(empty output)".to_string());
    }
    if query.has_explicit_max_results() && is_line_oriented_git_command(&validated) {
        return Ok(apply_git_max_results(out, query.max_results));
    }
    Ok(out.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn line_oriented_git_commands_exclude_patch_outputs() {
        assert!(is_line_oriented_git_command(&args(&["log", "--oneline"])));
        assert!(is_line_oriented_git_command(&args(&["log", "--", "-p"])));
        assert!(!is_line_oriented_git_command(&args(&["log", "-p"])));
        assert!(!is_line_oriented_git_command(&args(&["log", "--patch"])));
        assert!(!is_line_oriented_git_command(&args(&["log", "-u"])));

        assert!(is_line_oriented_git_command(&args(&[
            "diff-tree",
            "--name-only",
            "HEAD"
        ])));
        assert!(!is_line_oriented_git_command(&args(&["diff-tree", "HEAD"])));
        assert!(!is_line_oriented_git_command(&args(&[
            "diff-tree",
            "-p",
            "--stat",
            "HEAD"
        ])));

        assert!(is_line_oriented_git_command(&args(&["stash", "list"])));
        assert!(is_line_oriented_git_command(&args(&[
            "stash", "show", "--stat"
        ])));
        assert!(!is_line_oriented_git_command(&args(&["stash", "show"])));
        assert!(!is_line_oriented_git_command(&args(&[
            "stash", "show", "-p", "--stat"
        ])));
    }
}
