//! Shell command execution, watch-mode hint detection, status badges, and standalone `verify`.

use crate::compactor::{
    PreparedCommandOutput, format_exit_failure_label, prepare_compact_command_output,
    render_prepared_to_bytes,
};
use agyrs_core::ToolOutput;
use agyrs_core::budget::{clamp_output_to_bytes, slice_safe_chars, slice_utf8_bytes};
use agyrs_core::limits::MIN_VERIFY_MAX_CHARS;
use agyrs_core::process::{
    ExecOutput, exec_binary_async, find_windows_git_bash, windows_git_bash_path_env,
    windows_refreshed_path_env,
};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

/// Capture up to 8 MiB per stream so 2+ MB noisy build/test logs are preserved in full
/// before smart failure-line extraction compacts them into the caller's char/byte budget.
pub const VERIFY_MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;

pub fn cap_verify_command_display(cmd: &str, max_chars: usize, max_bytes: usize) -> String {
    if cmd.chars().count() <= max_chars && cmd.len() <= max_bytes {
        return cmd.to_string();
    }
    let char_cap = max_chars.saturating_sub(3).max(8);
    let byte_cap = max_bytes.saturating_sub(3).max(8);
    let clipped = slice_utf8_bytes(slice_safe_chars(cmd, char_cap), byte_cap);
    format!("{clipped}...")
}

pub fn format_status_badge(res: &ExecOutput) -> String {
    if res.error.is_some() {
        "ERROR".to_string()
    } else if res.timed_out {
        "TIMEOUT".to_string()
    } else if res.exit_code == Some(0) {
        "PASS".to_string()
    } else {
        format!("FAIL ({})", format_exit_failure_label(res.exit_code))
    }
}

pub fn detect_watch_mode_hint(command: &str) -> Option<&'static str> {
    let lower = command.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    if tokens.contains(&"--watch") || tokens.contains(&"--watchall") {
        return Some(
            "Hint: command uses watch flag; disable watch mode for one-shot verification.",
        );
    }
    if tokens.windows(2).any(|w| w == ["cargo", "watch"]) {
        return Some(
            "Hint: `cargo watch` runs in continuous watch mode; run `cargo test` or `cargo check` directly instead.",
        );
    }
    if tokens.contains(&"vitest")
        && !tokens
            .iter()
            .any(|&t| matches!(t, "run" | "--run" | "--no-watch" | "--watch=false"))
    {
        return Some(
            "Hint: `vitest` defaults to watch mode; use `vitest run` or pass `--run` for one-shot verification.",
        );
    }
    tokens
        .contains(&"nodemon")
        .then_some("Hint: `nodemon` runs in continuous watch mode; use a one-shot command instead.")
}

fn build_verify_shell_invocation(
    command: &str,
    is_windows: bool,
    has_env: impl Fn(&str) -> bool,
    windows_bash: Option<&Path>,
    path_env: impl FnOnce(Option<&Path>) -> Option<String>,
) -> (String, Vec<String>, Vec<(&'static str, String)>) {
    let mut env_pairs: Vec<(&'static str, String)> = [("CI", "1"), ("NO_COLOR", "1")]
        .into_iter()
        .filter(|(k, _)| !has_env(k))
        .map(|(k, v)| (k, v.to_string()))
        .collect();
    if !is_windows {
        return (
            "sh".to_string(),
            Vec::from(["-c", "--", command].map(str::to_owned)),
            env_pairs,
        );
    }
    if !has_env("PYTHONUTF8") {
        env_pairs.push(("PYTHONUTF8", "1".to_string()));
    }
    let (program, args) = if let Some(bash_path) = windows_bash {
        env_pairs.push(("MSYS_NO_PATHCONV", "1".to_string()));
        (
            bash_path.to_string_lossy().into_owned(),
            Vec::from(["-c", "--", command].map(str::to_owned)),
        )
    } else {
        (
            "cmd.exe".to_string(),
            Vec::from(["/d", "/s", "/c", command].map(str::to_owned)),
        )
    };
    if let Some(path_val) = path_env(windows_bash) {
        env_pairs.push(("PATH", path_val));
    }
    (program, args, env_pairs)
}

fn cached_windows_git_bash() -> Option<&'static Path> {
    if !cfg!(windows) {
        return None;
    }
    static WINDOWS_GIT_BASH: OnceLock<Option<PathBuf>> = OnceLock::new();
    WINDOWS_GIT_BASH
        .get_or_init(find_windows_git_bash)
        .as_deref()
}

pub async fn execute_verify_shell(
    command: &str,
    cwd: &Path,
    timeout_ms: u64,
) -> (ExecOutput, u128) {
    let started = Instant::now();
    let windows_bash = cached_windows_git_bash();
    let (program, args, owned_env) = build_verify_shell_invocation(
        command,
        cfg!(windows),
        |key| {
            if cfg!(windows) {
                std::env::var_os(key).is_some()
            } else {
                std::env::vars_os().any(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(key))
            }
        },
        windows_bash,
        |bash| bash.map_or_else(windows_refreshed_path_env, windows_git_bash_path_env),
    );
    let env_pairs: Vec<(&str, &str)> = owned_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let res = exec_binary_async(
        &program,
        &args,
        cwd,
        timeout_ms,
        VERIFY_MAX_CAPTURE_BYTES,
        &env_pairs,
    )
    .await;
    (res, started.elapsed().as_millis())
}

/// Combined result of running a verify command and preparing compacted output + watch hints.
pub struct ExecutedVerify {
    pub output: ExecOutput,
    pub duration_ms: u128,
    pub status: String,
    pub passed: bool,
    pub display_cmd: String,
    pub prepared: PreparedCommandOutput,
}

/// Runs a shell verify command, formats its status badge and display command, compacts raw
/// stdout/stderr into a `PreparedCommandOutput`, and appends watch-mode hints on timeout.
pub async fn execute_and_prepare_verify(
    command: &str,
    cwd: &Path,
    timeout_ms: u64,
    max_bytes: usize,
) -> ExecutedVerify {
    let (output, duration_ms) = execute_verify_shell(command, cwd, timeout_ms).await;
    prepare_executed_verify_in_dir(command, Some(cwd), output, duration_ms, max_bytes)
}

/// Prepare a capture supplied by a caller's executor using the same status and log rules as
/// the standalone verification command.
pub fn prepare_executed_verify(
    command: &str,
    output: ExecOutput,
    duration_ms: u128,
    max_bytes: usize,
) -> ExecutedVerify {
    prepare_executed_verify_in_dir(command, None, output, duration_ms, max_bytes)
}

/// Prepare a capture supplied by a caller's executor and optionally attach workspace-bounded
/// diagnostic source contexts when `cwd` is provided.
pub fn prepare_executed_verify_in_dir(
    command: &str,
    cwd: Option<&Path>,
    output: ExecOutput,
    duration_ms: u128,
    max_bytes: usize,
) -> ExecutedVerify {
    let status = format_status_badge(&output);
    let passed = output.error.is_none() && !output.timed_out && output.exit_code == Some(0);

    let max_cmd_bytes = ((max_bytes * 2) / 10).clamp(48, 240);
    let display_cmd = cap_verify_command_display(command, 200, max_cmd_bytes);

    let mut prepared = prepare_compact_command_output(
        &output.stdout,
        &output.stderr,
        output.exit_code,
        output.timed_out,
        output.error.as_deref(),
    );
    if let Some(dir) = cwd {
        prepared.attach_source_context_with_budget(dir, max_bytes);
    }
    if output.timed_out
        && let Some(hint) = detect_watch_mode_hint(command)
    {
        prepared.body_text.push('\n');
        prepared.body_text.push_str(hint);
    }

    ExecutedVerify {
        output,
        duration_ms,
        status,
        passed,
        display_cmd,
        prepared,
    }
}

/// Configuration for standalone command verification (`agyrs verify`).
#[derive(Debug, Clone, Copy)]
pub struct StandaloneVerifyConfig {
    pub timeout_sec: u64,
    pub max_chars: usize,
    pub max_bytes: usize,
}

impl Default for StandaloneVerifyConfig {
    fn default() -> Self {
        Self {
            timeout_sec: agyrs_core::limits::DEFAULT_VERIFY_TIMEOUT_SEC,
            max_chars: agyrs_core::limits::DEFAULT_VERIFY_MAX_CHARS,
            max_bytes: agyrs_core::limits::DEFAULT_INLINE_MAX_BYTES,
        }
    }
}

/// Executes a standalone shell command and compacts noisy build/test logs into a bounded summary.
/// Returns `is_error = false` only on `PASS` (exit code 0 without timeout/spawn error).
pub async fn run_standalone_verify(
    command: &str,
    cwd: &Path,
    config: StandaloneVerifyConfig,
) -> ToolOutput {
    run_standalone_verify_with(command, cwd, config, execute_and_prepare_verify).await
}

/// Validate and render a standalone check using the platform's selected executor.
pub async fn run_standalone_verify_with(
    command: &str,
    cwd: &Path,
    config: StandaloneVerifyConfig,
    execute: impl AsyncFnOnce(&str, &Path, u64, usize) -> ExecutedVerify,
) -> ToolOutput {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return ToolOutput::err("Error: verify command must be a non-empty string.");
    }

    let validated_cwd = match agyrs_core::paths::validate_existing_dir(cwd, "cwd") {
        Ok(dir) => dir,
        Err(err) => return ToolOutput::err(err),
    };

    let max_bytes = config.max_bytes.max(256);
    let min_chars = MIN_VERIFY_MAX_CHARS.min(max_bytes);
    let max_chars = config.max_chars.clamp(min_chars, max_bytes);
    let timeout_ms = config.timeout_sec.clamp(1, 3_600).saturating_mul(1_000);

    let executed = execute(trimmed, &validated_cwd, timeout_ms, max_bytes).await;
    let header = format!(
        "Verify [{} in {}ms] `{}`:\n",
        executed.status, executed.duration_ms, executed.display_cmd
    );

    let avail_body_bytes = max_bytes.saturating_sub(header.len()).max(128);
    let formatted = render_prepared_to_bytes(&executed.prepared, max_chars, avail_body_bytes);
    let combined = format!("{header}{formatted}");
    let out = if executed.passed {
        ToolOutput::ok(combined)
    } else {
        ToolOutput::err(combined)
    };
    clamp_output_to_bytes(out, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_hints_and_compactor_preserve_root_cause_in_noisy_log() {
        assert!(detect_watch_mode_hint("vitest").is_some());
        assert!(detect_watch_mode_hint("vitest run").is_none());
        assert!(detect_watch_mode_hint("cargo watch -x test").is_some());

        let mut noisy = String::new();
        for i in 0..400 {
            noisy.push_str(&format!("   Compiling crate-{i} v0.1.0\n"));
        }
        noisy.push_str("error[E0425]: cannot find value `missing_sym` in this scope\n");
        noisy.push_str(" --> src/main.rs:12:5\n");
        for i in 0..40 {
            noisy.push_str(&format!("   Compiling tail-crate-{i} v0.1.0\n"));
        }
        let prepared = prepare_compact_command_output(&noisy, "", Some(1), false, None);
        let compact = render_prepared_to_bytes(&prepared, 800, 800);
        assert!(compact.len() <= 800);
        assert!(compact.contains("missing_sym"), "{compact}");
    }

    #[tokio::test]
    async fn standalone_verify_reports_pass_fail_and_validation_errors() {
        let cwd = std::env::temp_dir();

        let empty = run_standalone_verify("   ", &cwd, StandaloneVerifyConfig::default()).await;
        assert!(empty.is_error);

        let missing_dir = cwd.join("agyrs-nonexistent-verify-dir-99999");
        let bad_cwd =
            run_standalone_verify("echo ok", &missing_dir, StandaloneVerifyConfig::default()).await;
        assert!(bad_cwd.is_error);

        let pass = run_standalone_verify(
            "echo standalone-ok",
            &cwd,
            StandaloneVerifyConfig::default(),
        )
        .await;
        assert!(!pass.is_error, "expected pass: {}", pass.text);
        assert!(pass.text.contains("Verify [PASS in "), "{}", pass.text);

        let fail = run_standalone_verify(
            "echo standalone-boom >&2; exit 1",
            &cwd,
            StandaloneVerifyConfig::default(),
        )
        .await;
        assert!(fail.is_error, "expected fail: {}", fail.text);
        assert!(fail.text.contains("Verify [FAIL"), "{}", fail.text);
        assert!(fail.text.contains("standalone-boom"), "{}", fail.text);
    }

    #[tokio::test]
    async fn execute_verify_shell_uses_dash_dash_separator_so_leading_dash_is_not_option() {
        let cwd = std::env::temp_dir();
        let (out, _) = execute_verify_shell("-definitely-not-a-valid-command", &cwd, 5_000).await;
        assert!(out.exit_code != Some(0));
        let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
        assert!(
            !combined.contains("invalid option") && !combined.contains("illegal option"),
            "shell must pass `--` before command so leading `-` is never parsed as shell option: {combined}"
        );
    }

    #[test]
    fn verify_shell_invocation_sets_pythonutf8_and_refreshed_path_on_windows_branches() {
        // 1. Windows Git Bash branch injects CI, NO_COLOR, PYTHONUTF8, MSYS_NO_PATHCONV, and PATH.
        let (prog_bash, args_bash, env_bash) = build_verify_shell_invocation(
            "pytest -q",
            true,
            |_| false,
            Some(Path::new(r"C:\Program Files\Git\usr\bin\bash.exe")),
            |bash| {
                assert!(bash.is_some());
                Some(r"C:\proc;C:\reg;C:\Program Files\Git\usr\bin".to_string())
            },
        );
        assert_eq!(prog_bash, r"C:\Program Files\Git\usr\bin\bash.exe");
        assert_eq!(args_bash, vec!["-c", "--", "pytest -q"]);
        assert!(env_bash.contains(&("CI", "1".to_string())));
        assert!(env_bash.contains(&("NO_COLOR", "1".to_string())));
        assert!(env_bash.contains(&("PYTHONUTF8", "1".to_string())));
        assert!(env_bash.contains(&("MSYS_NO_PATHCONV", "1".to_string())));
        assert!(env_bash.contains(&(
            "PATH",
            r"C:\proc;C:\reg;C:\Program Files\Git\usr\bin".to_string()
        )));

        // 2. Windows cmd.exe fallback injects PYTHONUTF8 and refreshed registry PATH (no MSYS_NO_PATHCONV).
        let (prog_cmd, args_cmd, env_cmd) = build_verify_shell_invocation(
            "python -c \"print(1)\"",
            true,
            |k| k.eq_ignore_ascii_case("CI"),
            None,
            |bash| {
                assert!(bash.is_none());
                Some(r"C:\proc;C:\reg".to_string())
            },
        );
        assert_eq!(prog_cmd, "cmd.exe");
        assert_eq!(args_cmd, vec!["/d", "/s", "/c", "python -c \"print(1)\""]);
        assert!(!env_cmd.iter().any(|(k, _)| *k == "CI"));
        assert!(env_cmd.contains(&("NO_COLOR", "1".to_string())));
        assert!(env_cmd.contains(&("PYTHONUTF8", "1".to_string())));
        assert!(!env_cmd.iter().any(|(k, _)| *k == "MSYS_NO_PATHCONV"));
        assert!(env_cmd.contains(&("PATH", r"C:\proc;C:\reg".to_string())));

        // 3. Respects existing PYTHONUTF8 env var on Windows and skips Windows-only env on Unix.
        let (_, _, env_keep_py) = build_verify_shell_invocation(
            "echo hi",
            true,
            |k| k.eq_ignore_ascii_case("PYTHONUTF8"),
            None,
            |_| None,
        );
        assert!(!env_keep_py.iter().any(|(k, _)| *k == "PYTHONUTF8"));

        let (prog_unix, args_unix, env_unix) = build_verify_shell_invocation(
            "echo hi",
            false,
            |_| false,
            None,
            |_| Some("unused".to_string()),
        );
        assert_eq!(prog_unix, "sh");
        assert_eq!(args_unix, vec!["-c", "--", "echo hi"]);
        assert!(
            !env_unix
                .iter()
                .any(|(k, _)| *k == "PYTHONUTF8" || *k == "PATH")
        );
    }
}
