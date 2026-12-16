//! High-signal failure and spawn diagnostics: `apply_patch` shell misuse, Windows DLL/MSYS crashes,
//! file locks, access denied, long paths, Bash CRLF, Windows 10013/10048 socket errors,
//! Store Python alias detection, TAP filtering, standalone sleep advice, and encoding hints.

mod file_lock;
mod rules;

pub use rules::is_long_standalone_sleep;

use crate::env::{BuiltEnv, StatError, invalidate_runtime_by_path, shared_stat_info};
use crate::exec::process_handle::ProcessHandle;
use crate::exec::runtimes::Runtime;
#[cfg(test)]
use crate::output::StreamEncoding;
use crate::output::{
    OutputChannel, decode_bytes, describe_fatal_exit_code, failure_detail, git_bash_path_hint,
    read_retained_tail_text,
};
use crate::shared::limits::{FAILURE_TAIL_BYTES, OUTPUT_CAP_BYTES, SPAWN_PATH_CHECK_MS};
use crate::win32::FileLocksInfo;
use agyrs_core::limits::HostKind;
use regex::Regex;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Detailed startup failure text paired with a user-actionable repair hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnFailureDescription {
    pub detail: String,
    pub hint: String,
}

/// Kept with the process across handoff, without retaining any filtered names or values.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FailureHintSettings {
    host: HostKind,
    scrubbed_env_count: usize,
    native_search: bool,
    pub(crate) lookup_file_locks: bool,
}

impl Default for FailureHintSettings {
    fn default() -> Self {
        Self {
            host: HostKind::Generic,
            scrubbed_env_count: 0,
            native_search: false,
            lookup_file_locks: true,
        }
    }
}

impl FailureHintSettings {
    pub(crate) fn new(host: HostKind, env: &BuiltEnv) -> Self {
        Self {
            host,
            scrubbed_env_count: env.scrubbed_credentials.len(),
            ..Self::default()
        }
    }

    /// Native argv is unavailable after handoff. Keep only the classification.
    pub(crate) fn set_native_search(&mut self, executable: &Path, args: &[String]) {
        self.native_search = executable
            .to_str()
            .is_some_and(|program| rules::is_search(program, args));
    }

    pub(crate) fn scrubbed_count(self, exit_code: i32) -> Option<usize> {
        (!matches!(exit_code, 0 | -1) && self.scrubbed_env_count > 0)
            .then_some(self.scrubbed_env_count)
    }

    fn settled_hint(self, ctx: &FailureHintContext<'_>, cwd: &Path) -> Option<String> {
        let lookup_dir = self.lookup_file_locks.then_some(cwd);
        let hint = diagnose_for_host(ctx, self.host, lookup_dir, self.native_search).or_else(|| {
            describe_fatal_exit_code(Some(ctx.exit_code)).map(|fatal| {
                format!(
                    "Process terminated abnormally ({fatal}). Prior side effects may exist; inspect state before retrying."
                )
            })
        });
        let Some(count) = self.scrubbed_count(ctx.exit_code) else {
            return hint;
        };
        let note = format!("Child environment filtered (scrubbed_env_count={count}).");
        Some(match hint {
            Some(detail) => format!("{detail} {note}"),
            None => note,
        })
    }
}

#[derive(Debug, Clone)]
pub struct FailureHintContext<'a> {
    pub exit_code: i32,
    pub command: &'a str,
    pub runtime: Runtime,
    pub merge_stderr: bool,
    pub stdout: &'a str,
    pub stderr: &'a str,
    pub stdout_tail: Option<&'a str>,
    pub stderr_tail: Option<&'a str>,
    pub stdout_channel: Option<&'a OutputChannel>,
    pub stderr_channel: Option<&'a OutputChannel>,
    pub known_python_dir: Option<&'a Path>,
}

static COMMAND_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[;\r\n|&()]+").expect("valid command split regex"));

static COMMAND_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""[^"]*"|'[^']*'|[^\s]+"#).expect("valid token regex"));

static ENV_ASSIGN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_]\w*=").expect("valid env assign regex"));

fn is_not_found_spawn_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::NotFound {
        return true;
    }
    // Win32 ERROR_FILE_NOT_FOUND (2), ERROR_PATH_NOT_FOUND (3), ERROR_DIRECTORY (267).
    matches!(err.raw_os_error(), Some(2 | 3 | 267))
}

fn is_name_too_long_spawn_error(err: &io::Error) -> bool {
    // Win32 ERROR_FILENAME_EXCED_RANGE (206).
    matches!(err.raw_os_error(), Some(206)) || err.to_string().contains("ENAMETOOLONG")
}

fn is_access_denied_spawn_error(err: &io::Error) -> bool {
    // Win32 ERROR_ACCESS_DENIED (5), ERROR_VIRUS_INFECTED (225), ERROR_VIRUS_DELETED (226).
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5 | 225 | 226))
}

/// Produce a bounded diagnostic detail & repair hint when spawning a child process fails.
///
/// On `ENOENT` / Win32 path-not-found errors, concurrently re-checks `cwd` and `executable`
/// within `SPAWN_PATH_CHECK_MS` (300 ms) via `shared_stat_info`, and immediately invalidates the
/// cached runtime path if the executable is no longer confirmed as a file.
pub async fn describe_spawn_failure(
    err: &io::Error,
    working_directory: &Path,
    executable: &Path,
    runtime: Runtime,
) -> SpawnFailureDescription {
    let raw_msg = err.to_string();
    if let Some(script_detail) = raw_msg.strip_prefix("SCRIPT_UNAVAILABLE: ") {
        return SpawnFailureDescription {
            detail: script_detail.to_string(),
            hint: "The runtime needs a temporary script file to preserve this command. Check TMP/TEMP and write access, then retry. Nothing was executed.".to_string(),
        };
    }

    if is_name_too_long_spawn_error(err) {
        return SpawnFailureDescription {
            detail: format!("{raw_msg}\nWrite the command to a script file and execute that file instead."),
            hint: "The command line is too long for Windows (32767 characters). Write it to a script file and execute that file instead.".to_string(),
        };
    }

    if is_access_denied_spawn_error(err) {
        return SpawnFailureDescription {
            detail: raw_msg,
            hint: "The executable could not be started due to Windows access denial (os error 5 / AV block). Verify permissions, check antivirus quarantine/exclusions, and inspect directory integrity labels (Low Mandatory Level) with icacls.".to_string(),
        };
    }

    let mut detail = raw_msg.clone();
    let mut hint = format!("The command could not be started: {raw_msg}");

    if is_not_found_spawn_error(err) {
        let cwd_path = if !working_directory.as_os_str().is_empty() {
            working_directory.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default()
        };

        let budget = Duration::from_millis(SPAWN_PATH_CHECK_MS);
        let cancel = CancellationToken::new();
        let (cwd_is_dir, exe_is_file) = tokio::join!(
            check_stat_kind(cwd_path.clone(), true, budget, cancel.clone()),
            check_stat_kind(executable.to_path_buf(), false, budget, cancel),
        );

        if exe_is_file != Some(true) && !executable.as_os_str().is_empty() {
            invalidate_runtime_by_path(executable);
        }

        let doctor = crate::shared::DOCTOR_COMMAND;
        let label = runtime.label();
        let setting = runtime.setting_name();
        let cwd_disp = cwd_path.display();
        let exe_disp = executable.display();

        let (extra_detail, next_hint) = match (cwd_is_dir, exe_is_file) {
            (Some(false), Some(false)) => (
                format!(
                    "\nThe bounded path check found that both the working directory and {label} path are unavailable."
                ),
                format!(
                    "The command did not start. The working directory is not available: {cwd_disp}. The configured {label} executable is also not available as a file: {exe_disp}. Correct cwd and verify {setting} or run {doctor}, then retry."
                ),
            ),
            (Some(false), _) => (
                "\nThe bounded path check found that the working directory is not available."
                    .to_string(),
                format!(
                    "The command did not start because the working directory is no longer available or is not a directory: {cwd_disp}. Set cwd to an existing directory, then retry."
                ),
            ),
            (_, Some(false)) => (
                format!(
                    "\nThe bounded path check found that the configured {label} executable is not available as a file."
                ),
                format!(
                    "The command did not start because the configured {label} executable is unavailable: {exe_disp}. Verify {setting} or run {doctor}, then retry."
                ),
            ),
            (Some(true), Some(true)) => (
                format!(
                    "\nA bounded path check found both the working directory and {label} executable, so the exact ENOENT cause remains unclear."
                ),
                format!(
                    "{label} could not be started (ENOENT), although a bounded follow-up check found both paths present. Recheck that cwd and the {label} executable remain reachable and usable: cwd {cwd_disp}, {label} {exe_disp}."
                ),
            ),
            _ => (
                format!(
                    "\nA bounded follow-up check could not determine whether cwd or the {label} executable disappeared."
                ),
                format!(
                    "{label} could not be started (ENOENT), and a bounded check could not identify the missing path. Recheck cwd ({cwd_disp}) and the configured {label} executable ({exe_disp}), then retry."
                ),
            ),
        };
        detail.push_str(&extra_detail);
        hint = next_hint;
    }

    SpawnFailureDescription { detail, hint }
}

async fn check_stat_kind(
    path: PathBuf,
    expect_dir: bool,
    budget: Duration,
    cancel: CancellationToken,
) -> Option<bool> {
    if path.as_os_str().is_empty() {
        return None;
    }
    match shared_stat_info(path, budget, cancel).await {
        Ok(Some(info)) => Some(if expect_dir {
            info.is_dir
        } else {
            info.is_file
        }),
        Ok(None)
        | Err(StatError::Io {
            kind: io::ErrorKind::NotFound | io::ErrorKind::NotADirectory,
            ..
        }) => Some(false),
        Err(_) => None,
    }
}

fn command_programs(command: &str) -> Vec<String> {
    if command.is_empty() {
        return Vec::new();
    }
    let mut programs = Vec::new();
    for segment in COMMAND_SPLIT_RE.split(command) {
        for m in COMMAND_TOKEN_RE.find_iter(segment) {
            let word = strip_outer_quotes(m.as_str());
            if word.is_empty() || ENV_ASSIGN_RE.is_match(word) {
                continue;
            }
            programs.push(word.to_string());
            break;
        }
    }
    programs
}

fn strip_outer_quotes(s: &str) -> &str {
    s.strip_prefix(['\'', '"'])
        .and_then(|t| t.strip_suffix(['\'', '"']))
        .unwrap_or(s)
}

/// Inspect a failed command's output streams and return a targeted repair hint if a known
/// failure pattern is recognized.
pub fn diagnose_failure_hint(ctx: &FailureHintContext<'_>) -> Option<String> {
    diagnose_for_host(ctx, HostKind::Generic, None, false)
}

fn diagnose_for_host(
    ctx: &FailureHintContext<'_>,
    host: HostKind,
    cwd: Option<&Path>,
    native_search: bool,
) -> Option<String> {
    // Skip clean exits (0) and pre-launch/admission sentinel (-1), while allowing negative Windows NTSTATUS crash codes.
    if ctx.exit_code == 0 || ctx.exit_code == -1 {
        return None;
    }

    if rules::is_empty_search(ctx, native_search) {
        return Some("No matches. This search returns exit code 1 for an empty result.".into());
    }

    let (stream_head, stream_tail) = if ctx.merge_stderr {
        (ctx.stdout, ctx.stdout_tail)
    } else {
        (ctx.stderr, ctx.stderr_tail)
    };

    let detail = failure_detail(stream_head, stream_tail);
    let programs = command_programs(ctx.command);

    // 1. `apply_patch` invoked in the shell.
    if let Some(hint) = rules::match_apply_patch_hint(ctx.exit_code, &programs, &detail, host) {
        return Some(hint);
    }

    // Linkers can report failures on stdout even when the driver warns on stderr.
    let stdout = if ctx.merge_stderr {
        String::new()
    } else {
        failure_detail(ctx.stdout, ctx.stdout_tail)
    };
    rules::match_windows_crash_hint(ctx, &detail)
        .or_else(|| rules::match_runtime_hint(ctx, &detail, &programs))
        .or_else(|| file_lock::hint(&detail, &stdout, cwd, FileLocksInfo::query_with_timeout))
        .or_else(|| rules::match_permission_path_hint(&detail))
        .or_else(|| rules::match_port_conflict_hint(&detail))
        .or_else(|| {
            if ctx.runtime != Runtime::Bash {
                return None;
            }
            if !ctx.merge_stderr
                && ctx.stderr.is_empty()
                && ctx.stderr_tail.is_none_or(str::is_empty)
            {
                return git_bash_path_hint(&stdout);
            }
            git_bash_path_hint(&detail)
        })
        .or_else(|| rules::match_encoding_hint(ctx, &detail))
}

/// Convenience helper diagnosing a settled [`ProcessHandle`], reading retained head and tail
/// (at least `FAILURE_TAIL_BYTES`) directly from its diagnostic [`OutputChannel`].
pub fn diagnose_handle_failure_hint(
    handle: &ProcessHandle,
    exit_code: i32,
    command: &str,
    tail_bytes: usize,
    known_python_dir: Option<&Path>,
) -> Option<String> {
    if exit_code == 0 || exit_code == -1 {
        return None;
    }
    let stdout_head = decode_bytes(
        &handle.stdout().memory_head_range(0, OUTPUT_CAP_BYTES),
        handle.stdout().encoding(),
        true,
    );
    let stderr_head = decode_bytes(
        &handle.stderr().memory_head_range(0, OUTPUT_CAP_BYTES),
        handle.stderr().encoding(),
        true,
    );
    let effective_tail = tail_bytes.max(FAILURE_TAIL_BYTES);
    let stdout_tail = if handle.stdout().total_bytes() > OUTPUT_CAP_BYTES as u64 {
        read_retained_tail_text(handle.stdout(), effective_tail, false)
    } else {
        None
    };
    let stderr_tail =
        if !handle.merge_stderr() && handle.stderr().total_bytes() > OUTPUT_CAP_BYTES as u64 {
            read_retained_tail_text(handle.stderr(), effective_tail, false)
        } else {
            None
        };
    let ctx = FailureHintContext {
        exit_code,
        command,
        runtime: handle.runtime(),
        merge_stderr: handle.merge_stderr(),
        stdout: &stdout_head,
        stderr: &stderr_head,
        stdout_tail: stdout_tail.as_deref(),
        stderr_tail: stderr_tail.as_deref(),
        stdout_channel: Some(handle.stdout()),
        stderr_channel: Some(handle.stderr()),
        known_python_dir,
    };
    handle.failure_hints.settled_hint(&ctx, handle.cwd())
}

#[cfg(test)]
#[path = "failure_hint_tests.rs"]
mod tests;
