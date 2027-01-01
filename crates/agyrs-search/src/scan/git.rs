//! Read-only hardened `git` query execution for `batch_search`.

use crate::parse::types::{QueryBudget, SearchBody, SearchQuery};
use agyrs_core::git::{
    exec_hardened_git_capture, harden_git_exec_args, validate_readonly_git_args,
};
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
    let mut patch = false;
    let mut implicit_patch = false;
    let mut summary = false;
    for flag in args.iter().map(String::as_str).take_while(|a| *a != "--") {
        match flag {
            // Name-only modes suppress patch text in either option order.
            "--name-only" | "--name-status" => return false,
            "--no-patch" | "-s" => {
                patch = false;
                implicit_patch = false;
            }
            "--patch" | "--patch-with-stat" | "--patch-with-raw" | "--binary" => patch = true,
            "-c" | "--cc" | "--remerge-diff" => implicit_patch = true,
            _ if flag.starts_with("-L") => implicit_patch = true,
            _ if flag.starts_with("-p")
                || flag.starts_with("-u")
                || flag.starts_with("-U")
                || flag.starts_with("--unified") =>
            {
                patch = true
            }
            _ if is_diff_summary_flag(flag) => summary = true,
            _ => {}
        }
    }
    // Combined diffs and line history imply a patch only without a summary format.
    patch || (implicit_patch && !summary)
}

fn is_line_oriented_git_command(validated_args: &[String]) -> bool {
    let subcmd = validated_args.first().map(String::as_str).unwrap_or("");
    let rest = validated_args.get(1..).unwrap_or(&[]);
    let flags_before_sep = || rest.iter().take_while(|a| a.as_str() != "--");
    match subcmd {
        "grep" | "ls-files" | "branch" | "tag" | "shortlog" | "rev-list" | "ls-tree"
        | "show-ref" | "blame" | "remote" | "worktree" | "check-ignore" | "rev-parse"
        | "describe" | "merge-base" | "for-each-ref" | "name-rev" | "cherry" | "count-objects" => {
            true
        }
        "log" | "reflog" => !has_patch_flag(rest),
        "status" => !flags_before_sep().any(|a| a.starts_with("-v") || a == "--verbose"),
        "diff" => !has_patch_flag(rest) && flags_before_sep().any(|a| is_diff_summary_flag(a)),
        "show" | "range-diff" => {
            !has_patch_flag(rest)
                && flags_before_sep()
                    .any(|a| is_diff_summary_flag(a) || matches!(a.as_str(), "-s" | "--no-patch"))
        }
        "diff-tree" => !has_patch_flag(rest) && flags_before_sep().any(|a| is_diff_summary_flag(a)),
        "stash" => match rest.first().map(String::as_str) {
            Some("list") => !has_patch_flag(&rest[1..]),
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

fn git_body(out: &str, max_results: usize, truncated: bool) -> SearchBody {
    let mut result = SearchBody::new(out.to_owned());
    if truncated {
        result.coverage.scan_gap("git_output_limit");
        result.coverage.omit("git_output_limit");
    }
    if max_results == usize::MAX {
        return result;
    }
    let lines: Vec<&str> = out.lines().collect();
    if lines.len() <= max_results {
        return result;
    }
    result.coverage.omit("max_results");
    let shown = lines[..max_results].join("\n");
    result.text = if truncated {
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
    };
    result
}

pub async fn run_git_query(
    query: &SearchQuery,
    git_cwd: &Path,
    budget: &QueryBudget,
) -> Result<SearchBody, String> {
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

    let (res, gap) = if let Some(ref cancel) = budget.cancel {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err("Search cancelled.".to_string()),
            out = exec_hardened_git_capture(&exec_args, git_cwd, timeout_ms, MAX_GIT_OUTPUT_BYTES) => out,
        }
    } else {
        exec_hardened_git_capture(&exec_args, git_cwd, timeout_ms, MAX_GIT_OUTPUT_BYTES).await
    };
    let truncated = gap.is_some();

    if let Some(err) = res.error {
        return Err(format!("git execution error: {err}"));
    }
    if res.timed_out {
        return Err("git query timed out".to_string());
    }
    if subcmd == "reflog"
        && validated.get(1).is_some_and(|action| action == "exists")
        && matches!(res.exit_code, Some(0 | 1))
        && res.stdout.is_empty()
        && res.stderr.is_empty()
        && !truncated
    {
        return Ok(SearchBody::new(if res.exit_code == Some(0) {
            "(reflog exists)".to_string()
        } else {
            "(no reflog)".to_string()
        }));
    }
    if res.exit_code != Some(0) {
        if subcmd == "check-ignore" && res.exit_code == Some(1) && res.stderr.trim().is_empty() {
            let out = res.stdout.trim_end();
            return Ok(if out.is_empty() {
                SearchBody::new("(not ignored)".to_string())
            } else if query.has_explicit_max_results() {
                git_body(out, query.max_results, truncated)
            } else {
                git_body(out, usize::MAX, truncated)
            });
        }
        if subcmd == "grep"
            && res.exit_code == Some(1)
            && res.stdout.trim().is_empty()
            && res.stderr.trim().is_empty()
        {
            return Ok(SearchBody::new("(no matches)".to_string()));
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
        return Ok(git_body("(empty output)", usize::MAX, truncated));
    }
    if query.has_explicit_max_results() && is_line_oriented_git_command(&validated) {
        return Ok(git_body(out, query.max_results, truncated));
    }
    Ok(git_body(out, usize::MAX, truncated))
}

#[cfg(test)]
mod readonly_tests;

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
        for flag in [
            "-p",
            "-pu",
            "-pU0",
            "--patch",
            "-u",
            "-U3",
            "--unified=3",
            "--patch-with-raw",
            "--patch-with-stat",
            "--binary",
            "-c",
            "--cc",
            "--remerge-diff",
            "-L1,2:file",
        ] {
            assert!(
                !is_line_oriented_git_command(&args(&["log", flag])),
                "{flag}"
            );
            assert!(
                is_line_oriented_git_command(&args(&["log", "--", flag])),
                "{flag}"
            );
        }
        for flag in ["-v", "-vv", "--verbose"] {
            assert!(
                !is_line_oriented_git_command(&args(&["status", flag])),
                "{flag}"
            );
            assert!(
                is_line_oriented_git_command(&args(&["status", "--", flag])),
                "{flag}"
            );
        }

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

        for flags in [
            ["--binary", "--name-only"],
            ["--name-status", "-p"],
            ["--cc", "--stat"],
            ["-c", "--raw"],
            ["-p", "--no-patch"],
        ] {
            assert!(
                is_line_oriented_git_command(&args(&["log", flags[0], flags[1]])),
                "{flags:?}"
            );
        }
        assert!(!is_line_oriented_git_command(&args(&[
            "log", "--binary", "--stat"
        ])));
        assert!(!is_line_oriented_git_command(&args(&["log", "-s", "-p"])));
        assert!(is_line_oriented_git_command(&args(&["stash", "list"])));
        assert!(!is_line_oriented_git_command(&args(&[
            "stash", "list", "-p"
        ])));
        assert!(!is_line_oriented_git_command(&args(&[
            "stash",
            "list",
            "--patch-with-stat"
        ])));
        assert!(is_line_oriented_git_command(&args(&[
            "stash", "show", "--stat"
        ])));
        assert!(!is_line_oriented_git_command(&args(&["stash", "show"])));
        assert!(!is_line_oriented_git_command(&args(&[
            "stash", "show", "-p", "--stat"
        ])));
    }
}
