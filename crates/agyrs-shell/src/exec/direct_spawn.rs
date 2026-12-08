//! Conservative direct-spawn fast-path parser for trivial single-command Bash/Pwsh runs.
//!
//! Only launches native Windows `.exe`/`.com` executables directly via `CreateProcessW` when
//! argv tokenization is unambiguously literal and no shell builtins, aliases, cmdlets,
//! metacharacters, `login`, `BASH_ENV`, or MSYS2 POSIX path-conversion hazards are present.

use crate::env::{DirectResolveMode, resolve_direct_executable};
use crate::exec::bash_process::{MAX_DIRECT_COMMAND_BYTES, has_non_empty_env};
use crate::exec::runner::LaunchRequest;
use crate::exec::runtimes::Runtime;
use crate::shared::settings::{DEFAULT_PATHEXT, is_direct_spawn_enabled};
use crate::win32::SpawnSpec;

const BASH_BUILTINS_AND_KEYWORDS: &[&str] = &[
    "echo",
    "printf",
    "pwd",
    "cd",
    "test",
    "[",
    "[[",
    "true",
    "false",
    "kill",
    "exec",
    "eval",
    "exit",
    "export",
    "unset",
    "set",
    "env",
    "which",
    "type",
    "command",
    "builtin",
    "alias",
    "unalias",
    "source",
    ".",
    "read",
    "shift",
    "return",
    "break",
    "continue",
    "trap",
    "umask",
    "ulimit",
    "times",
    "wait",
    "jobs",
    "fg",
    "bg",
    "hash",
    "help",
    "history",
    "local",
    "declare",
    "typeset",
    "readonly",
    "let",
    "shopt",
    "enable",
    "caller",
    "compgen",
    "complete",
    "compopt",
    "bind",
    "dirs",
    "pushd",
    "popd",
    "disown",
    "fc",
    "getopts",
    "logout",
    "mapfile",
    "readarray",
    "suspend",
    "if",
    "then",
    "else",
    "elif",
    "fi",
    "for",
    "while",
    "until",
    "do",
    "done",
    "case",
    "esac",
    "select",
    "function",
    "time",
    "coproc",
    "in",
];

const PWSH_ALIASES_AND_KEYWORDS: &[&str] = &[
    "?",
    "%",
    "ac",
    "cat",
    "cd",
    "cd..",
    "cd\\",
    "cd~",
    "chdir",
    "clc",
    "clear",
    "clhy",
    "cli",
    "clp",
    "cls",
    "clv",
    "cnsn",
    "compare",
    "configuration",
    "copy",
    "cp",
    "cpi",
    "cpp",
    "curl",
    "cvpa",
    "dbp",
    "del",
    "diff",
    "dir",
    "dnsn",
    "ebp",
    "echo",
    "epal",
    "epcsv",
    "erase",
    "etsn",
    "exsn",
    "fc",
    "fhx",
    "fl",
    "foreach",
    "ft",
    "fw",
    "gal",
    "gbp",
    "gc",
    "gcb",
    "gci",
    "gcm",
    "gcs",
    "gdr",
    "gerr",
    "ghy",
    "gi",
    "gin",
    "gjb",
    "gl",
    "gm",
    "gmo",
    "gp",
    "gps",
    "gpv",
    "group",
    "gsn",
    "gsv",
    "gtz",
    "gu",
    "gv",
    "h",
    "help",
    "history",
    "icm",
    "iex",
    "ihy",
    "ii",
    "importsystemmodules",
    "ipal",
    "ipcsv",
    "ipmo",
    "irm",
    "iwr",
    "kill",
    "ls",
    "man",
    "md",
    "measure",
    "mi",
    "mkdir",
    "mount",
    "move",
    "mp",
    "mv",
    "nal",
    "ndr",
    "ni",
    "nmo",
    "nsn",
    "nv",
    "ogv",
    "oh",
    "oss",
    "pause",
    "popd",
    "prompt",
    "ps",
    "psconsolehostreadline",
    "pushd",
    "pwd",
    "r",
    "rbp",
    "rcjb",
    "rcsn",
    "rd",
    "rdr",
    "ren",
    "ri",
    "rjb",
    "rm",
    "rmdir",
    "rmo",
    "rni",
    "rnp",
    "rp",
    "rsn",
    "rv",
    "rvpa",
    "safegetcommand",
    "sajb",
    "sal",
    "saps",
    "sasv",
    "sbp",
    "scb",
    "select",
    "set",
    "shcm",
    "si",
    "sl",
    "sleep",
    "sls",
    "sort",
    "sp",
    "spjb",
    "spps",
    "spsv",
    "start",
    "stz",
    "sv",
    "tabexpansion2",
    "tee",
    "tnc",
    "type",
    "wget",
    "where",
    "which",
    "wjb",
    "write",
    // Keywords
    "begin",
    "break",
    "catch",
    "class",
    "clean",
    "continue",
    "data",
    "do",
    "dynamicparam",
    "else",
    "elseif",
    "end",
    "enum",
    "exit",
    "filter",
    "finally",
    "for",
    "function",
    "if",
    "inlinescript",
    "parallel",
    "param",
    "process",
    "return",
    "sequence",
    "switch",
    "throw",
    "trap",
    "try",
    "until",
    "using",
    "while",
    "workflow",
];

const PWSH_CMDLET_VERBS: &[&str] = &[
    "add",
    "approve",
    "assert",
    "backup",
    "block",
    "build",
    "checkpoint",
    "clear",
    "close",
    "compare",
    "complete",
    "compress",
    "confirm",
    "connect",
    "convert",
    "convertfrom",
    "convertto",
    "copy",
    "debug",
    "deny",
    "deploy",
    "disable",
    "disconnect",
    "dismount",
    "edit",
    "enable",
    "enter",
    "exit",
    "expand",
    "export",
    "find",
    "foreach",
    "format",
    "get",
    "grant",
    "group",
    "hide",
    "import",
    "initialize",
    "install",
    "invoke",
    "join",
    "limit",
    "lock",
    "measure",
    "merge",
    "mount",
    "move",
    "new",
    "open",
    "optimize",
    "out",
    "ping",
    "pop",
    "protect",
    "publish",
    "push",
    "read",
    "receive",
    "redo",
    "register",
    "remove",
    "rename",
    "repair",
    "request",
    "reset",
    "resize",
    "resolve",
    "restart",
    "restore",
    "resume",
    "revoke",
    "save",
    "search",
    "select",
    "send",
    "set",
    "show",
    "skip",
    "sort",
    "split",
    "start",
    "step",
    "stop",
    "submit",
    "suspend",
    "switch",
    "sync",
    "tee",
    "test",
    "trace",
    "unblock",
    "undo",
    "uninstall",
    "unlock",
    "unprotect",
    "unpublish",
    "unregister",
    "update",
    "use",
    "wait",
    "watch",
    "where",
    "write",
];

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

/// Attempt to build a direct [`SpawnSpec`] bypassing `bash.exe`/`pwsh.exe` for trivial commands.
pub(crate) fn try_prepare_direct_spawn(req: &LaunchRequest) -> Option<SpawnSpec> {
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

    let executable = resolve_direct_executable(&cmd_name, path_env, pathext, mode)?;
    if executable
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_non_msvc_direct_exe)
    {
        return None;
    }
    Some(SpawnSpec {
        executable,
        args,
        cwd: req.cwd.clone(),
        env: req.env.clone(),
        has_stdin: req.stdin.is_some(),
        merge_stderr: req.options.effective_merge_stderr(),
        use_job: true,
    })
}

#[cfg(test)]
#[path = "direct_spawn_tests.rs"]
mod tests;
