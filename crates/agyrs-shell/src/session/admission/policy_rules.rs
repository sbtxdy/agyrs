//! Command-specific admission policy rules: wrappers, ripgrep, git, destructive ops, and publish gates.

use super::policy::{SegToken, is_env_assign};

pub(super) const WRAPPERS: &[&str] = &[
    "command", "env", "exec", "builtin", "nohup", "time", "nice", "winpty", "call", "&", "xargs",
    "timeout", "stdbuf", "sudo", "doas", "chrt", "taskset", "ionice",
];

const GIT_ARG_FLAGS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
    "--config-env",
    "--exec-path",
];

const XARGS_VAL_FLAGS: &[&str] = &[
    "-n",
    "-L",
    "-P",
    "-I",
    "-d",
    "-E",
    "-a",
    "-s",
    "-R",
    "-J",
    "--max-args",
    "--max-lines",
    "--max-procs",
    "--delimiter",
    "--arg-file",
    "--max-chars",
    "--process-slot-var",
];

const IONICE_VAL_FLAGS: &[&str] = &[
    "-c",
    "--class",
    "-n",
    "--classdata",
    "-p",
    "--pid",
    "-P",
    "--pgid",
    "-u",
    "--uid",
];

pub(super) fn check_ripgrep_pre_flags(args: &[SegToken]) -> Result<(), String> {
    for tok in args {
        let t = tok.text.as_str();
        if t == "--" {
            break;
        }
        if t == "--pre"
            || t.starts_with("--pre=")
            || t == "--pre-glob"
            || t.starts_with("--pre-glob=")
        {
            return Err("ripgrep --pre execution".into());
        }
    }
    Ok(())
}

fn skip_flags_with_values(
    tokens: &[SegToken],
    mut idx: usize,
    val_flags: &[&str],
    cluster: Option<(&[u8], &[u8])>,
) -> usize {
    while idx < tokens.len() && tokens[idx].text.starts_with('-') {
        let flag = tokens[idx].text.as_str();
        if flag == "--" {
            idx += 1;
            break;
        }
        let takes_val = val_flags.contains(&flag)
            || cluster.is_some_and(|(no_arg, val)| short_cluster_takes_val(flag, no_arg, val));
        idx += if takes_val { 2 } else { 1 };
    }
    idx
}

pub(super) fn skip_wrapper_prefix(
    stem: &str,
    tokens: &[SegToken],
    mut idx: usize,
) -> Result<usize, String> {
    match stem {
        "sudo" | "doas" => Err("privileged execution".into()),
        "env" => skip_env_prefix(tokens, idx),
        "timeout" => {
            idx = skip_flags_with_values(
                tokens,
                idx,
                &["-s", "--signal", "-k", "--kill-after"],
                None,
            );
            Ok(if idx < tokens.len() { idx + 1 } else { idx })
        }
        "stdbuf" => Ok(skip_flags_with_values(
            tokens,
            idx,
            &["-i", "-o", "-e", "--input", "--output", "--error"],
            None,
        )),
        "xargs" => Ok(skip_flags_with_values(
            tokens,
            idx,
            XARGS_VAL_FLAGS,
            Some((b"0rtpxo", b"nLPIdEasRJ")),
        )),
        "ionice" => Ok(skip_flags_with_values(
            tokens,
            idx,
            IONICE_VAL_FLAGS,
            Some((b"t", b"cnpPu")),
        )),
        "chrt" => {
            let mut pid_mode = false;
            while idx < tokens.len() && tokens[idx].text.starts_with('-') {
                let flag = tokens[idx].text.as_str();
                if flag == "--" {
                    idx += 1;
                    break;
                }
                if matches!(flag, "-p" | "--pid") {
                    pid_mode = true;
                }
                idx += if matches!(
                    flag,
                    "-T" | "--sched-runtime" | "-P" | "--sched-period" | "-D" | "--sched-deadline"
                ) {
                    2
                } else {
                    1
                };
            }
            Ok(if !pid_mode && idx < tokens.len() {
                idx + 1
            } else {
                idx
            })
        }
        "taskset" => {
            let (mut pid_mode, mut inline_mask) = (false, false);
            while idx < tokens.len() && tokens[idx].text.starts_with('-') {
                let flag = tokens[idx].text.as_str();
                if flag == "--" {
                    idx += 1;
                    break;
                }
                if matches!(flag, "-p" | "--pid") {
                    pid_mode = true;
                }
                if matches!(flag, "-c" | "--cpu-list") {
                    inline_mask = true;
                    idx += 2;
                    continue;
                }
                if flag.starts_with("--cpu-list=") {
                    inline_mask = true;
                    idx += 1;
                    continue;
                }
                if !flag.starts_with("--")
                    && let Some(body) = flag.strip_prefix('-')
                    && let Some(c_pos) = body.find('c')
                {
                    if body[..c_pos].contains('p') {
                        pid_mode = true;
                    }
                    inline_mask = true;
                    idx += if c_pos + 1 < body.len() { 1 } else { 2 };
                    continue;
                }
                idx += 1;
            }
            Ok(if !pid_mode && !inline_mask && idx < tokens.len() {
                idx + 1
            } else {
                idx
            })
        }
        "nice" => Ok(skip_flags_with_values(
            tokens,
            idx,
            &["-n", "--adjustment"],
            None,
        )),
        "exec" => Ok(skip_flags_with_values(tokens, idx, &["-a"], None)),
        _ => Ok(skip_flags_with_values(tokens, idx, &[], None)),
    }
}

fn short_cluster_takes_val(flag: &str, no_arg: &[u8], val_flags: &[u8]) -> bool {
    if flag.starts_with("--") || flag.len() < 3 {
        return false;
    }
    let body = &flag.as_bytes()[1..];
    let Some((&last, prefix)) = body.split_last() else {
        return false;
    };
    val_flags.contains(&last) && prefix.iter().all(|b| no_arg.contains(b))
}

fn skip_env_prefix(tokens: &[SegToken], mut idx: usize) -> Result<usize, String> {
    while idx < tokens.len() {
        let t = &tokens[idx].text;
        if t == "--split-string"
            || t.starts_with("--split-string=")
            || (t.starts_with('-') && !t.starts_with("--") && t[1..].contains('S'))
        {
            return Err("env --split-string requires host approval".into());
        }
        if matches!(t.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
            idx += 2;
        } else if t.starts_with('-') || (!tokens[idx].quoted && is_env_assign(t)) {
            idx += 1;
        } else {
            break;
        }
    }
    Ok(idx)
}

fn has_posix_short_flag(args: &[SegToken], short: char) -> bool {
    args.iter().any(|arg| {
        arg.text.starts_with('-') && !arg.text.starts_with("--") && arg.text[1..].contains(short)
    })
}

fn has_posix_flag(args: &[SegToken], short: char, long: &str) -> bool {
    args.iter().any(|arg| arg.text == long) || has_posix_short_flag(args, short)
}

fn has_pwsh_flag(args: &[SegToken], flag: &str) -> bool {
    args.iter().any(|t| {
        let name = t.text.split(':').next().unwrap_or_default();
        name.len() > 1 && flag.starts_with(&name.to_ascii_lowercase())
    })
}

fn has_cmd_switch(args: &[SegToken], sw: char) -> bool {
    args.iter().any(|t| {
        t.text.starts_with('/')
            && t.text[1..]
                .split('/')
                .any(|p| p.eq_ignore_ascii_case(&sw.to_string()))
    })
}

fn is_dangerous_git_config_key(entry: &str) -> bool {
    let key = entry
        .split_once('=')
        .map_or(entry, |(k, _)| k)
        .trim()
        .to_ascii_lowercase();
    key.starts_with("alias.")
        || matches!(
            key.as_str(),
            "core.fsmonitor"
                | "core.sshcommand"
                | "core.hookspath"
                | "core.editor"
                | "core.pager"
                | "core.askpass"
                | "diff.external"
                | "credential.helper"
                | "gpg.program"
                | "sequence.editor"
        )
        || (key.starts_with("credential.") && key.ends_with(".helper"))
        || key.contains(".textconv")
        || key.contains(".smudge")
        || key.contains(".clean")
        || key.contains(".process")
        || key.contains(".uploadpack")
        || key.contains(".receivepack")
        || key.contains(".program")
}

fn check_git_config_entry(entry: &str) -> Result<(), String> {
    if is_dangerous_git_config_key(entry) {
        let key = entry.split_once('=').map_or(entry, |(k, _)| k).trim();
        return Err(format!("git config override ({key})"));
    }
    Ok(())
}

fn read_only_git_config(args: &[SegToken]) -> bool {
    let mut operands = 0;
    let mut read_mode = false;
    let mut tokens = args.iter().enumerate();
    while let Some((index, token)) = tokens.next() {
        match token.text.as_str() {
            "get" | "list" if index == 0 => read_mode = true,
            "-f" | "--file" | "--blob" | "--type" | "--default" | "--value" => {
                if tokens.next().is_none() {
                    return false;
                }
            }
            "--get" | "--get-all" | "--get-regexp" | "--get-urlmatch" | "--list" | "-l" => {
                read_mode = true;
            }
            "--global" | "--system" | "--local" | "--worktree" | "--show-origin"
            | "--show-scope" | "--name-only" | "--includes" | "--no-includes" | "-z" | "--null"
            | "--bool" | "--int" | "--path" | "--all" | "--regexp" => {}
            flag if ["--type=", "--file=", "--blob=", "--default=", "--value="]
                .iter()
                .any(|prefix| flag.starts_with(prefix)) => {}
            flag if flag.starts_with('-') => return false,
            _ => operands += 1,
        }
    }
    read_mode || operands == 1
}

fn push_is_dry_run(args: &[SegToken]) -> bool {
    // Only count a standalone switch. An option value or a ref after -- is data.
    let mut dry_run = false;
    for token in args {
        match token.text.as_str() {
            "--" => break,
            "-n" | "--dry-run" => dry_run = true,
            "-v" | "--verbose" | "-q" | "--quiet" | "-u" | "--set-upstream" | "-f" | "--force"
            | "--force-with-lease" | "--all" | "--tags" | "--porcelain" | "--mirror"
            | "--delete" | "-d" | "--atomic" | "--follow-tags" | "--prune" | "--progress" => {}
            option if option.starts_with('-') => return false,
            _ => {}
        }
    }
    dry_run
}

fn restore_only_staged(args: &[SegToken]) -> bool {
    let mut staged = false;
    let mut tokens = args.iter().map(|arg| arg.text.as_str());
    while let Some(arg) = tokens.next() {
        match arg {
            "--" => break,
            "-s" | "--source" => {
                tokens.next();
            }
            "--staged" => staged = true,
            "--quiet" | "--progress" | "--no-progress" | "--patch" => {}
            option if option.starts_with("--source=") || option.starts_with("-s") => {}
            option if option.starts_with('-') => {
                if !option[1..].chars().all(|ch| matches!(ch, 'S' | 'p' | 'q')) {
                    return false;
                }
                staged |= option.contains('S');
            }
            _ => {}
        }
    }
    staged
}

pub(super) fn check_git_rules(cmd: &str, args: &[SegToken]) -> Result<(), String> {
    if cmd != "git" {
        return Ok(());
    }
    let mut i = 0usize;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--" {
            i += 1;
            break;
        }
        if t == "--exec-path" || t.starts_with("--exec-path=") {
            return Err("git --exec-path".into());
        }
        if matches!(t, "-c" | "--config-env") {
            if let Some(val) = args.get(i + 1) {
                check_git_config_entry(&val.text)?;
            }
            i += 2;
        } else if let Some(val) = t
            .strip_prefix("-c")
            .filter(|v| !v.is_empty())
            .or_else(|| t.strip_prefix("--config-env="))
        {
            check_git_config_entry(val)?;
            i += 1;
        } else if GIT_ARG_FLAGS.contains(&t) {
            i += 2;
        } else if t.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    let Some(sub) = args.get(i).map(|t| t.text.as_str()) else {
        return Ok(());
    };
    let rest = &args[i + 1..];
    match sub {
        "push" if push_is_dry_run(rest) => Ok(()),
        "push" | "filter-branch" | "filter-repo" => Err(format!("git {sub}")),
        "config" if !read_only_git_config(rest) => Err("git config mutation".into()),
        "branch"
            if has_posix_short_flag(rest, 'D')
                || (has_posix_flag(rest, 'd', "--delete")
                    && has_posix_flag(rest, 'f', "--force")) =>
        {
            Err("git branch force deletion".into())
        }
        "stash"
            if rest
                .first()
                .is_some_and(|arg| matches!(arg.text.as_str(), "drop" | "clear")) =>
        {
            Err("git stash deletion".into())
        }
        "checkout" | "restore"
            if rest
                .iter()
                .any(|arg| matches!(arg.text.as_str(), "." | "./" | ".\\" | ":/"))
                && !(sub == "restore" && restore_only_staged(rest)) =>
        {
            Err(format!("git {sub} entire working tree"))
        }
        "reset" if rest.iter().any(|t| t.text == "--hard") => Err("git reset --hard".into()),
        "clean" => {
            let mut j = 0usize;
            while j < rest.len() {
                let t = &rest[j].text;
                if matches!(t.as_str(), "-e" | "--exclude") {
                    j += 2;
                    continue;
                }
                if t == "--force" || (t.starts_with('-') && !t.starts_with("--") && t.contains('f'))
                {
                    return Err("git clean -f".into());
                }
                j += 1;
            }
            Ok(())
        }
        "clone" | "submodule" => {
            let mut j = 0usize;
            while j < rest.len() {
                let t = rest[j].text.as_str();
                if t == "--" {
                    break;
                }
                if matches!(t, "-c" | "--config") {
                    if let Some(val) = rest.get(j + 1) {
                        check_git_config_entry(&val.text)?;
                    }
                    j += 2;
                    continue;
                }
                if let Some(val) = t
                    .strip_prefix("--config=")
                    .or_else(|| t.strip_prefix("-c").filter(|v| !v.is_empty()))
                {
                    check_git_config_entry(val)?;
                    j += 1;
                    continue;
                }
                if matches!(t, "-u" | "--upload-pack") || t.starts_with("--upload-pack=") {
                    return Err(format!("git {sub} --upload-pack"));
                }
                j += 1;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(super) fn check_destructive_ops(cmd: &str, args: &[SegToken]) -> Result<(), String> {
    if cmd == "rm"
        && (has_posix_flag(args, 'r', "--recursive") || has_posix_short_flag(args, 'R'))
        && has_posix_flag(args, 'f', "--force")
    {
        return Err("recursive forced delete (rm)".into());
    }
    if matches!(
        cmd,
        "rm" | "remove-item" | "ri" | "del" | "erase" | "rd" | "rmdir"
    ) && has_pwsh_flag(args, "-recurse")
        && has_pwsh_flag(args, "-force")
    {
        return Err(format!("recursive forced delete ({cmd})"));
    }
    if matches!(cmd, "rmdir" | "rd") && has_cmd_switch(args, 's') && has_cmd_switch(args, 'q') {
        return Err(format!("recursive forced delete ({cmd} /s /q)"));
    }
    if matches!(cmd, "del" | "erase") && has_cmd_switch(args, 's') {
        return Err(format!("recursive delete ({cmd} /s)"));
    }
    if cmd == "shred" || cmd == "mkfs" || cmd.starts_with("mkfs.") || cmd == "diskpart" {
        return Err(cmd.to_string());
    }
    if cmd == "format"
        && args.iter().any(|t| {
            let b = t.text.as_bytes();
            b.len() >= 2
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && (b.len() == 2 || matches!(b[2], b'\\' | b'/'))
        })
    {
        return Err("format drive".into());
    }
    Ok(())
}

fn publish_option_takes_value(cmd: &str, group: &str, flag: &str) -> bool {
    match (cmd, flag) {
        ("npm" | "yarn", "-w")
        | (
            "npm" | "pnpm" | "yarn",
            "--workspace" | "--registry" | "--prefix" | "--userconfig" | "--tag" | "--access"
            | "--loglevel" | "--cache",
        )
        | (
            "pnpm",
            "-F"
            | "--filter"
            | "--filter-prod"
            | "-C"
            | "--dir"
            | "--config-dir"
            | "--store-dir"
            | "--virtual-store-dir"
            | "--reporter"
            | "--workspace-concurrency",
        )
        | ("yarn", "--cwd" | "--cache-folder" | "--use-yarnrc" | "--mutex")
        | (
            "uv",
            "--project"
            | "--directory"
            | "--config-file"
            | "--cache-dir"
            | "--color"
            | "-p"
            | "--python"
            | "--allow-insecure-host",
        )
        | ("poetry", "-C" | "--directory" | "-P" | "--project")
        | (
            "docker",
            "-c" | "--context" | "--config" | "-H" | "--host" | "-l" | "--log-level"
            | "--tlscacert" | "--tlscert" | "--tlskey",
        )
        | (
            "cargo",
            "--manifest-path" | "--config" | "--color" | "--target-dir" | "--registry" | "-Z"
            | "-C",
        ) => true,
        (
            "docker",
            "-f"
            | "--file"
            | "-p"
            | "--project-name"
            | "--project-directory"
            | "--env-file"
            | "--profile"
            | "--parallel"
            | "--progress"
            | "--ansi",
        ) => group == "compose",
        ("yarn", "-j" | "--jobs" | "--from" | "--include" | "--exclude") => group == "foreach",
        _ => false,
    }
}

fn is_publish(cmd: &str, args: &[SegToken]) -> bool {
    let mut tokens = args.iter().map(|token| token.text.as_str());
    let mut group = "";
    while let Some(arg) = tokens.next() {
        if arg.starts_with('-') {
            // An attached value (e.g. --file=...) consumes no additional word.
            if publish_option_takes_value(cmd, group, arg) {
                tokens.next();
            }
            continue;
        }
        match (cmd, group, arg) {
            ("cargo", "", toolchain) if toolchain.starts_with('+') => {}
            ("yarn", "", "workspace") => {
                tokens.next(); // workspace name
            }
            ("yarn", "", "workspaces")
            | ("yarn", "workspaces", "foreach")
            | ("yarn", "" | "foreach", "npm")
            | ("dotnet", "", "nuget")
            | ("docker", "", "image" | "manifest" | "compose") => group = arg,
            ("docker", "" | "image" | "compose", "build") | ("docker", "", "buildx") => {
                return tokens
                    .take_while(|&flag| flag != "--")
                    .any(|flag| matches!(flag, "--push" | "--push=true"));
            }
            ("docker", _, "push") | ("dotnet", "nuget", "push" | "publish") => return true,
            (_, "" | "npm" | "foreach", "publish") => return cmd != "dotnet",
            // Only recognized command groups can lead to a nested publish verb.
            _ => return false,
        }
    }
    false
}

pub(super) fn check_system_and_publish(cmd: &str, args: &[SegToken]) -> Result<(), String> {
    let pos: Vec<&str> = args
        .iter()
        .map(|t| t.text.as_str())
        .filter(|s| !s.starts_with(['-', '/']))
        .collect();
    match cmd {
        "reg"
            if pos.first().is_some_and(|s| {
                s.eq_ignore_ascii_case("delete") || s.eq_ignore_ascii_case("add")
            }) =>
        {
            Err(format!("reg {}", pos[0].to_ascii_lowercase()))
        }
        "bcdedit" | "shutdown" | "stop-computer" | "restart-computer" => Err(cmd.to_string()),
        "sc" if pos
            .first()
            .is_some_and(|s| s.eq_ignore_ascii_case("delete")) =>
        {
            Err("sc delete".into())
        }
        "start-process" => Err("PowerShell Start-Process".into()),
        "npm" | "cargo" | "pnpm" | "yarn" | "uv" | "poetry" | "dotnet" | "docker"
            if is_publish(cmd, args) =>
        {
            Err(format!("{cmd} publish"))
        }
        "twine" if pos.first().is_some_and(|s| *s == "upload") => Err("twine upload".into()),
        "gh" if matches!(
            pos.get(..2),
            Some(["repo", "delete"] | ["release", "delete"])
        ) =>
        {
            Err(format!("gh {} {}", pos[0], pos[1]))
        }
        _ => Ok(()),
    }
}
