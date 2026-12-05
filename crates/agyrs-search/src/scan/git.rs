//! Read-only hardened `git` query execution for `batch_search`.

use crate::parse::types::{QueryBudget, SearchQuery};
use agyrs_core::git::{exec_hardened_git_async, harden_git_exec_args, validate_readonly_git_args};
use std::path::Path;

const MAX_GIT_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_GIT_TIMEOUT_MS: u64 = 10_000;
const MIN_GIT_TIMEOUT_MS: u64 = 250;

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
    Ok(if out.is_empty() {
        "(empty output)".to_string()
    } else {
        out.to_string()
    })
}
