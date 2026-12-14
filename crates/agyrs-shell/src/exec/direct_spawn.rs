//! Conservative direct-spawn fast-path parser for trivial single-command Bash/Pwsh runs.
//!
//! Launches native Windows `.exe`/`.com` executables directly via `CreateProcessW` and safe
//! `.cmd`/`.bat` shims via `cmd.exe` batch quoting when argv tokenization is unambiguously
//! literal and no shell builtins, aliases, cmdlets, metacharacters, `login`, `BASH_ENV`, `CD`
//! variable hazards, or MSYS2 POSIX path-conversion hazards are present.

use crate::env::{
    DirectResolveMode, DirectTarget, cmd_executable_from, is_bare_versioned_name,
    resolve_direct_target,
};
use crate::exec::bash_process::{MAX_DIRECT_COMMAND_BYTES, has_non_empty_env};
use crate::exec::direct_keywords::{
    BASH_BUILTINS_AND_KEYWORDS, PWSH_ALIASES_AND_KEYWORDS, PWSH_CMDLET_VERBS,
};
use crate::exec::runner::LaunchRequest;
use crate::exec::runtimes::Runtime;
use crate::shared::settings::{DEFAULT_PATHEXT, is_direct_spawn_enabled};
use crate::shared::win_path::has_drive_root_prefix;
use crate::win32::{SpawnSpec, build_cmd_batch_command_line};
use std::path::PathBuf;

/// Direct-execution plan returned by [`try_prepare_direct_spawn`], bypassing `bash.exe`/`pwsh.exe`.
#[derive(Debug, Clone)]
pub(crate) enum DirectSpawnPlan {
    Native(SpawnSpec),
    Batch {
        spec: SpawnSpec,
        batch_path: PathBuf,
    },
}

fn env_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn is_disallowed_unquoted(ch: char, runtime: Runtime) -> bool {
    if ch.is_control() && ch != ' ' && ch != '\t' {
        return true;
    }
    if matches!(
        ch,
        '|' | '&'
            | ';'
            | '<'
            | '>'
            | '('
            | ')'
            | '{'
            | '}'
            | '$'
            | '`'
            | '*'
            | '?'
            | '['
            | ']'
            | '~'
            | '#'
            | '!'
    ) {
        return true;
    }
    match runtime {
        Runtime::Bash => ch == '\\',
        Runtime::Pwsh => matches!(ch, ',' | '@' | '%' | '\u{2018}'..='\u{201F}'),
        _ => true,
    }
}

/// Tokenize a single-line simple command with zero expansions/metacharacters.
pub(crate) fn parse_simple_command(
    command: &str,
    runtime: Runtime,
) -> Option<(String, Vec<String>)> {
    if !matches!(runtime, Runtime::Bash | Runtime::Pwsh) {
        return None;
    }

    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut closed_quote = false;
    let mut chars = command.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    if runtime == Runtime::Pwsh && chars.peek() == Some(&'\'') {
                        return None;
                    }
                    quote = None;
                    closed_quote = true;
                } else if ch.is_control() && ch != ' ' && ch != '\t' {
                    return None;
                } else {
                    cur.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    if runtime == Runtime::Pwsh && chars.peek() == Some(&'"') {
                        return None;
                    }
                    quote = None;
                    closed_quote = true;
                } else if (ch.is_control() && ch != ' ' && ch != '\t')
                    || ch == '$'
                    || ch == '`'
                    || (runtime == Runtime::Bash && matches!(ch, '\\' | '!'))
                {
                    return None;
                } else {
                    cur.push(ch);
                }
            }
            Some(_) => return None,
            None => {
                if ch == ' ' || ch == '\t' {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                        closed_quote = false;
                    }
                } else if ch == '\'' || ch == '"' {
                    if runtime == Runtime::Pwsh
                        && ((!in_token && tokens.is_empty()) || closed_quote)
                    {
                        return None;
                    }
                    in_token = true;
                    quote = Some(ch);
                } else if is_disallowed_unquoted(ch, runtime)
                    || (runtime == Runtime::Pwsh
                        && (closed_quote || (cur.starts_with('-') && ch == ':')))
                {
                    return None;
                } else {
                    in_token = true;
                    cur.push(ch);
                }
            }
        }
    }

    if quote.is_some() {
        return None;
    }
    if in_token {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        return None;
    }

    let cmd = tokens.remove(0);
    Some((cmd, tokens))
}

fn is_valid_bare_command_name(cmd: &str) -> bool {
    !cmd.is_empty()
        && cmd.is_ascii()
        && !cmd.starts_with('.')
        && !cmd.starts_with('-')
        && !is_bare_versioned_name(cmd)
        && cmd
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_shell_builtin_or_alias(cmd: &str, runtime: Runtime) -> bool {
    match runtime {
        Runtime::Bash => BASH_BUILTINS_AND_KEYWORDS.contains(&cmd),
        Runtime::Pwsh => {
            let lower = cmd.to_ascii_lowercase();
            if PWSH_ALIASES_AND_KEYWORDS.contains(&lower.as_str()) {
                return true;
            }
            if let Some((verb, _noun)) = lower.split_once('-')
                && PWSH_CMDLET_VERBS.contains(&verb)
            {
                return true;
            }
            false
        }
        _ => true,
    }
}

fn is_non_msvc_direct_exe(cmd: &str) -> bool {
    cmd.eq_ignore_ascii_case("cmd") || cmd.eq_ignore_ascii_case("cmd.exe")
}

fn has_msys_path_hazard(arg: &str) -> bool {
    arg.starts_with('/')
        || arg.contains(":/")
        || arg.contains("=/")
        || arg.contains(",/")
        || arg.contains(";/")
        || arg.contains("@/")
        || arg.contains("+/")
        || (arg.starts_with('-') && arg.contains('/'))
}

fn env_or_process(env: &[(String, String)], key: &str) -> Option<String> {
    if env.is_empty() {
        std::env::var(key).ok()
    } else {
        env_value(env, key).map(str::to_string)
    }
}

fn resolve_cmd_executable_for_batch(env: &[(String, String)]) -> Option<PathBuf> {
    let comspec = if env.is_empty() {
        std::env::var_os("COMSPEC")
            .filter(|v| !v.is_empty() && !v.to_string_lossy().trim().is_empty())
            .map(PathBuf::from)
    } else {
        env_value(env, "COMSPEC")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    let cmd_exe = comspec.unwrap_or_else(|| cmd_executable_from(|k| env_or_process(env, k)));
    let is_cmd_exe = cmd_exe
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe"));
    (is_cmd_exe && cmd_exe.is_file()).then_some(cmd_exe)
}

pub(super) fn prepare_batch_shim_plan(
    req: &LaunchRequest,
    batch_path: PathBuf,
    args: Vec<String>,
) -> Option<DirectSpawnPlan> {
    let cwd_raw = req.cwd.to_string_lossy();
    if cwd_raw.starts_with(r"\\")
        || cwd_raw.starts_with("//")
        || cwd_raw.encode_utf16().count() >= 248
    {
        return None;
    }

    let has_cd_override = if req.env.is_empty() {
        std::env::var_os("CD").is_some()
    } else {
        env_value(&req.env, "CD").is_some()
    };
    if args.iter().any(|a| a.contains('%')) && has_cd_override {
        return None;
    }

    if req.runtime == Runtime::Native
        && !has_drive_root_prefix(env_value(&req.env, "COMSPEC")?.trim())
    {
        return None;
    }
    let cmd_exe = resolve_cmd_executable_for_batch(&req.env)?;
    build_cmd_batch_command_line(&cmd_exe, &batch_path, &args).ok()?;

    Some(DirectSpawnPlan::Batch {
        spec: SpawnSpec {
            executable: cmd_exe,
            args,
            cwd: req.cwd.clone(),
            env: req.env.clone(),
            has_stdin: req.stdin.is_some(),
            merge_stderr: req.options.effective_merge_stderr(),
            use_job: true,
        },
        batch_path,
    })
}

/// Attempt to build a direct [`DirectSpawnPlan`] bypassing `bash.exe`/`pwsh.exe` for trivial commands.
pub(crate) fn try_prepare_direct_spawn(req: &LaunchRequest) -> Option<DirectSpawnPlan> {
    if !is_direct_spawn_enabled()
        || !matches!(req.runtime, Runtime::Bash | Runtime::Pwsh)
        || req.login
        || req.command.contains('\0')
        || req.command.len() > MAX_DIRECT_COMMAND_BYTES
    {
        return None;
    }

    if req.runtime == Runtime::Bash && has_non_empty_env(&req.env, "BASH_ENV") {
        return None;
    }

    let (cmd_name, args) = parse_simple_command(&req.command, req.runtime)?;
    if !is_valid_bare_command_name(&cmd_name)
        || is_non_msvc_direct_exe(&cmd_name)
        || is_shell_builtin_or_alias(&cmd_name, req.runtime)
    {
        return None;
    }

    if req.runtime == Runtime::Bash {
        let pathconv_disabled = if req.env.is_empty() {
            std::env::var("MSYS_NO_PATHCONV").is_ok_and(|v| v == "1")
        } else {
            env_value(&req.env, "MSYS_NO_PATHCONV") == Some("1")
        };
        if !pathconv_disabled && args.iter().any(|a| has_msys_path_hazard(a)) {
            return None;
        }
    }

    let (path_owned, pathext_owned);
    let (path_env, pathext) = if req.env.is_empty() {
        path_owned = std::env::var("PATH").unwrap_or_default();
        pathext_owned = std::env::var("PATHEXT").unwrap_or_else(|_| DEFAULT_PATHEXT.to_string());
        (path_owned.as_str(), pathext_owned.as_str())
    } else {
        (
            env_value(&req.env, "PATH").unwrap_or(""),
            env_value(&req.env, "PATHEXT").unwrap_or(DEFAULT_PATHEXT),
        )
    };

    let mode = match req.runtime {
        Runtime::Bash => DirectResolveMode::Bash,
        Runtime::Pwsh => DirectResolveMode::Pwsh,
        _ => return None,
    };

    match resolve_direct_target(&cmd_name, path_env, pathext, mode)? {
        DirectTarget::NativeExe(executable) => {
            if executable
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_non_msvc_direct_exe)
            {
                return None;
            }
            Some(DirectSpawnPlan::Native(SpawnSpec {
                executable,
                args,
                cwd: req.cwd.clone(),
                env: req.env.clone(),
                has_stdin: req.stdin.is_some(),
                merge_stderr: req.options.effective_merge_stderr(),
                use_job: true,
            }))
        }
        DirectTarget::BatchShim(batch_path) => prepare_batch_shim_plan(req, batch_path, args),
    }
}

#[cfg(test)]
#[path = "direct_spawn_tests.rs"]
mod tests;
