//! Conservative direct-spawn plans for simple commands and bounded Git Bash pipelines.
//!
//! Launches native Windows `.exe`/`.com` executables directly via `CreateProcessW` and safe
//! `.cmd`/`.bat` shims via `cmd.exe` batch quoting when argv tokenization is unambiguously
//! literal and no shell builtins, aliases, cmdlets, metacharacters, `login`, `BASH_ENV`, `CD`
//! variable hazards, or MSYS2 POSIX path-conversion hazards are present.

#[path = "direct_micro.rs"]
mod micro;
use crate::env::{
    DirectResolveMode, DirectTarget, is_bare_versioned_name, is_windowsapps_dir,
    merge_extra_env_case_insensitive, resolve_direct_target,
};
use crate::exec::bash_process::{MAX_DIRECT_COMMAND_BYTES, has_non_empty_env};
use crate::exec::direct_git::DirectGit;
use crate::exec::direct_keywords::{
    BASH_BUILTINS_AND_KEYWORDS, BASH_RESERVED_ENV, BASH_RESERVED_PREFIXES,
    PWSH_ALIASES_AND_KEYWORDS, PWSH_CMDLET_VERBS,
};
use crate::exec::native_process::is_pwsh_smart_quote;
use crate::exec::runner::LaunchRequest;
use crate::exec::runtimes::Runtime;
use crate::shared::credentials::should_scrub_env;
use crate::shared::settings::{DEFAULT_PATHEXT, is_direct_spawn_enabled};
use crate::shared::shell_lex::QuoteDialect;
use crate::shared::win_path::{has_drive_root_prefix, is_bare_drive, is_symlink_or_reparse_point};
use crate::win32::{SpawnSpec, build_cmd_batch_command_line};
use agyrs_core::paths::{
    has_windows_ntfs_ads, is_windows_reserved_device_path, normalize_msys_path, rel_posix_under,
    strip_windows_verbatim, to_posix_path,
};
pub(super) use micro::prepare_bash_micro;
use std::fs::File;
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Direct-execution plan returned by [`try_prepare_direct_spawn`], bypassing `bash.exe`/`pwsh.exe`.
#[derive(Debug, Clone)]
pub(crate) enum DirectSpawnPlan {
    Native(SpawnSpec),
    Batch {
        spec: SpawnSpec,
        batch_path: PathBuf,
    },
}

pub(super) fn env_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

// Even non-login Bash can read ~/.bashrc when it detects an SSH client.
// Startup may also emit compatibility, descriptor and nesting diagnostics.
fn requires_bash_startup(env: &[(String, String)]) -> bool {
    const MARKERS: [&str; 4] = ["BASH_COMPAT", "BASH_XTRACEFD", "SSH_CLIENT", "SSH2_CLIENT"];

    // Bash increments SHLVL before warning at 1000. Reject unusual spellings.
    fn safe_level(value: &str) -> bool {
        (1..=3).contains(&value.len())
            && value.bytes().all(|b| b.is_ascii_digit())
            && value.parse::<u16>().is_ok_and(|level| level < 999)
    }

    if env.is_empty() {
        return MARKERS.iter().any(|key| std::env::var_os(key).is_some())
            || std::env::var_os("SHLVL").is_some_and(|v| !v.to_str().is_some_and(safe_level));
    }
    env.iter().any(|(key, value)| {
        MARKERS.iter().any(|name| key.eq_ignore_ascii_case(name))
            || (key.eq_ignore_ascii_case("SHLVL") && !safe_level(value))
    })
}

// A quoted/escaped assignment is not an unquoted policy prefix. Inspect the original
// spelling before quote removal, and leave any such command to the real shell.
fn bash_assignments<'a>(
    command: &'a str,
    env: &[(String, String)],
) -> Option<(&'a str, Vec<(String, String)>)> {
    let mut rest = command.trim_start_matches([' ', '\t']);
    let mut assignments = Vec::new();
    while let Some((word, tail)) = rest.split_once([' ', '\t']) {
        let Some((key, value)) = word.split_once('=') else {
            break;
        };
        // An empty SpawnSpec environment inherits the process. Never replace it with
        // a block consisting only of the command's assignments.
        if env.is_empty()
            || !literal_assignment(key, value)
            || env
                .iter()
                .chain(&assignments)
                .any(|(existing, _)| existing != key && existing.eq_ignore_ascii_case(key))
        {
            return None;
        }
        assignments.push((key.to_owned(), value.to_owned()));
        rest = tail.trim_start_matches([' ', '\t']);
    }
    Some((rest, assignments))
}

fn literal_assignment(key: &str, value: &str) -> bool {
    if key.is_empty()
        || key.as_bytes()[0].is_ascii_digit()
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || !value
            .chars()
            .all(|ch| ch.is_alphanumeric() || "_.,:=+-".contains(ch))
        || should_scrub_env(key, value)
    {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    let key = upper.as_str();
    !BASH_RESERVED_ENV.contains(&key)
        && (!key.starts_with("GIT_") || key == "GIT_OPTIONAL_LOCKS")
        && !BASH_RESERVED_PREFIXES
            .iter()
            .any(|&prefix| key.starts_with(prefix))
}

fn bash_path_separator(token: &str, next: Option<char>) -> bool {
    let path = if token.starts_with('-') {
        token.split_once('=').map_or(token, |(_, path)| path)
    } else {
        token
    };
    (is_bare_drive(path) || has_drive_root_prefix(path))
        && next.is_some_and(|ch| !QuoteDialect::Bash.is_double_quote_escape('\\', ch))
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
        Runtime::Pwsh => ch.is_whitespace() || matches!(ch, ',' | '@' | '%'),
        _ => true,
    }
}

/// Tokenize a single-line simple command with zero expansions/metacharacters.
pub(crate) fn parse_simple_command(
    command: &str,
    runtime: Runtime,
) -> Option<(String, Vec<String>, bool)> {
    if !matches!(runtime, Runtime::Bash | Runtime::Pwsh) {
        return None;
    }

    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut closed_quote = false;
    let mut bash_quoted_path = false;
    let mut chars = command.chars().peekable();

    while let Some(ch) = chars.next() {
        // PowerShell recognizes typographic delimiters even inside ASCII quotes.
        if runtime == Runtime::Pwsh && is_pwsh_smart_quote(ch) {
            return None;
        }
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
                    || (runtime == Runtime::Bash && ch == '!')
                {
                    return None;
                } else {
                    if runtime == Runtime::Bash && ch == '\\' {
                        if !bash_path_separator(&cur, chars.peek().copied()) {
                            return None;
                        }
                        bash_quoted_path = true;
                    }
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
    Some((cmd, tokens, bash_quoted_path))
}

// Reject aliases and reparse points when bypassing a launcher or resolving an
// explicit path. Check read and execute access on the same handle as the image.
pub(super) fn open_local_exe(path: &Path) -> Option<(File, PathBuf)> {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_EXECUTE: u32 = 0x0020;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    let raw = path.to_str()?;
    if !has_drive_root_prefix(raw)
        || !path.extension()?.eq_ignore_ascii_case("exe")
        || has_windows_ntfs_ads(raw)
        || is_windows_reserved_device_path(raw)
        || is_windowsapps_dir(path.parent()?)
    {
        return None;
    }
    let target = std::fs::canonicalize(path).ok()?;
    let plain = strip_windows_verbatim(target.clone());
    if !plain
        .to_str()?
        .eq_ignore_ascii_case(&raw.replace('/', "\\"))
    {
        return None;
    }
    let mut file = File::options()
        .access_mode(GENERIC_READ | FILE_EXECUTE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || is_symlink_or_reparse_point(&metadata) {
        return None;
    }
    let mut magic = [0; 2];
    file.read_exact(&mut magic).ok()?;
    (magic == *b"MZ").then_some((file, target))
}

fn quoted_bash_exe(command: &str, name: &str) -> Option<DirectTarget> {
    let tail = command
        .strip_prefix('"')?
        .strip_prefix(name)?
        .strip_prefix('"')?;
    if !tail.is_empty() && !tail.starts_with([' ', '\t']) {
        return None;
    }
    let path = PathBuf::from(name);
    open_local_exe(&path)?;
    Some(DirectTarget::NativeExe(path))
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

// For the newly accepted Bash forms, reproduce the exported PWD only for
// ordinary drive paths. Leave mount points and ambiguous environments to Bash.
fn bash_direct_pwd(req: &LaunchRequest, executable: &Path) -> Option<String> {
    let cwd = req.cwd.to_str()?;
    if req.env.is_empty()
        || !has_drive_root_prefix(cwd)
        || cwd.encode_utf16().count() >= 248
        || req
            .env
            .iter()
            .any(|(key, _)| key != "PWD" && key.eq_ignore_ascii_case("PWD"))
    {
        return None;
    }
    let convert = match env_value(&req.env, "MSYS_NO_PATHCONV") {
        Some("1") => false,
        None => true,
        _ => return None,
    };
    if convert && has_non_empty_env(&req.env, "MSYS2_ENV_CONV_EXCL") {
        return None;
    }
    if req.executable.is_absolute() {
        let bin = req.executable.parent()?;
        if !bin.file_name()?.eq_ignore_ascii_case("bin") {
            return None;
        }
        let parent = bin.parent()?;
        let root = if parent.file_name()?.eq_ignore_ascii_case("usr") {
            parent.parent()?
        } else if crate::env::is_git_bin_bash_wrapper(&req.executable) {
            parent
        } else {
            return None;
        };
        // MSYS programs see POSIX PWD even with native path conversion enabled.
        if rel_posix_under(root, &req.cwd).is_some()
            || (convert && rel_posix_under(&root.join("usr"), executable).is_some())
        {
            return None;
        }
    }
    if ["TEMP", "TMP"]
        .iter()
        .filter_map(|key| env_value(&req.env, key))
        .any(|dir| !dir.is_empty() && rel_posix_under(Path::new(dir), &req.cwd).is_some())
    {
        return None;
    }

    let drive = cwd.as_bytes()[0] as char;
    let suffix = to_posix_path(&cwd[2..]);
    let suffix = suffix.trim_end_matches('/');
    let posix = format!("/{}{suffix}", drive.to_ascii_lowercase());
    if let Some(inherited) = env_value(&req.env, "PWD")
        && inherited != posix
        && rel_posix_under(Path::new(normalize_msys_path(inherited).as_ref()), &req.cwd)
            .is_some_and(|relative| relative.is_empty())
    {
        // Bash preserves a valid inherited Windows spelling, even with conversion on.
        return has_drive_root_prefix(inherited).then(|| inherited.to_owned());
    }
    if convert {
        let suffix = if suffix.is_empty() { "/" } else { suffix };
        Some(format!("{}:{suffix}", drive.to_ascii_uppercase()))
    } else {
        Some(posix)
    }
}

fn resolve_cmd_executable_for_batch(env: &[(String, String)]) -> Option<PathBuf> {
    let cmd_exe = if env.is_empty() {
        PathBuf::from(std::env::var_os("COMSPEC")?)
    } else {
        PathBuf::from(env_value(env, "COMSPEC")?.trim())
    };
    (has_drive_root_prefix(cmd_exe.to_str()?)
        && cmd_exe.file_name()?.eq_ignore_ascii_case("cmd.exe")
        && cmd_exe.is_file())
    .then_some(cmd_exe)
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

    // Native argv has no source shell for fallback. It must carry its own COMSPEC.
    if req.runtime == Runtime::Native && req.env.is_empty() {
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

    let (command, assignments) = if req.runtime == Runtime::Bash {
        bash_assignments(&req.command, &req.env)?
    } else {
        (req.command.as_str(), Vec::new())
    };
    let (cmd_name, args, bash_quoted_path) = parse_simple_command(command, req.runtime)?;
    let explicit_exe = req.runtime == Runtime::Bash && has_drive_root_prefix(&cmd_name);
    if !explicit_exe
        && (!is_valid_bare_command_name(&cmd_name)
            || is_non_msvc_direct_exe(&cmd_name)
            || is_shell_builtin_or_alias(&cmd_name, req.runtime))
    {
        return None;
    }

    if req.runtime == Runtime::Bash {
        if has_non_empty_env(&req.env, &format!("BASH_FUNC_{cmd_name}%%"))
            || has_non_empty_env(&req.env, "SHELLOPTS")
            || has_non_empty_env(&req.env, "BASHOPTS")
            || requires_bash_startup(&req.env)
        {
            return None;
        }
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

    let target = if explicit_exe {
        quoted_bash_exe(command, &cmd_name)?
    } else {
        resolve_direct_target(&cmd_name, path_env, pathext, mode)?
    };
    let mut plan = match target {
        DirectTarget::NativeExe(mut executable) => {
            if executable
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_non_msvc_direct_exe)
            {
                return None;
            }
            let mut env = req.env.clone();
            merge_extra_env_case_insensitive(&mut env, &assignments);
            if req.runtime == Runtime::Pwsh
                && let Some(git_args) = DirectGit::eligible_args(&cmd_name, &args)
                && let Some(git) = DirectGit::resolve(&executable, &mut env, git_args)
            {
                executable = git.executable;
            }
            DirectSpawnPlan::Native(SpawnSpec {
                executable,
                args,
                cwd: req.cwd.clone(),
                env,
                has_stdin: req.stdin.is_some(),
                merge_stderr: req.options.effective_merge_stderr(),
                use_job: true,
            })
        }
        DirectTarget::BatchShim(batch_path) if assignments.is_empty() => {
            prepare_batch_shim_plan(req, batch_path, args)?
        }
        DirectTarget::BatchShim(_) => return None,
    };
    if !assignments.is_empty() || explicit_exe || bash_quoted_path {
        let spec = match &mut plan {
            DirectSpawnPlan::Native(spec) | DirectSpawnPlan::Batch { spec, .. } => spec,
        };
        let pwd = bash_direct_pwd(req, &spec.executable)?;
        merge_extra_env_case_insensitive(&mut spec.env, &[("PWD".into(), pwd)]);
    }
    Some(plan)
}

#[cfg(test)]
#[path = "direct_spawn_tests.rs"]
mod tests;
