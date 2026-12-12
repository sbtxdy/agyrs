//! Lexical command-policy gate blocking high-risk operations unless run via `run_command`.

use super::policy_subshell::{ShellExec, find_shell_exec_flag};
use super::policy_targets::{
    check_protected_target, check_write_delete_targets, collect_protected_roots,
};
use crate::exec::Runtime;
use crate::shared::shell_lex::{QuoteDialect, QuoteMode, step_quote_chars, try_open_quote};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub(super) struct SegToken {
    pub(super) text: String,
    pub(super) quoted: bool,
}
#[derive(Default, Debug)]
struct Segment {
    tokens: Vec<SegToken>,
    redirects: Vec<String>,
}

const PRINT_OR_SEARCH: &[&str] = &[
    "echo",
    "printf",
    "write-output",
    "write-host",
    "write-verbose",
    "write-debug",
    "write-warning",
    "write-error",
    "rg",
    "grep",
    "egrep",
    "fgrep",
    "ag",
    "ack",
    "ripgrep",
    "select-string",
    "sls",
    "findstr",
];
const WRAPPERS: &[&str] = &[
    "command", "env", "exec", "builtin", "nohup", "time", "nice", "winpty", "call", "&",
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

const MAX_SHELL_NESTING_DEPTH: usize = 3;

pub(super) fn check_native_policy(
    program: &str,
    args: &[String],
    cwd: &Path,
    read_only_dirs: &[PathBuf],
) -> Result<(), String> {
    let program = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "native argv requires an executable name".to_owned())?;
    let name = command_stem(program);
    if WRAPPERS.contains(&name.as_str())
        || matches!(
            name.as_str(),
            "bash" | "sh" | "zsh" | "dash" | "ash" | "pwsh" | "powershell" | "cmd" | "wsl"
        )
    {
        return Err("native argv does not support shell interpreters or wrappers".into());
    }
    let tokens: Vec<_> = std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(|text| SegToken {
            text: text.to_owned(),
            quoted: true,
        })
        .collect();
    check_segment_tokens(
        &tokens,
        cwd,
        &collect_protected_roots(cwd, read_only_dirs),
        0,
    )
}

pub(super) fn check_command_policy(
    command: &str,
    runtime: Runtime,
    cwd: &Path,
    read_only_dirs: &[PathBuf],
) -> Result<(), String> {
    if runtime == Runtime::Python {
        return Ok(());
    }
    let protected = collect_protected_roots(cwd, read_only_dirs);
    check_segments(command, runtime == Runtime::Pwsh, cwd, &protected, 0)
}

fn check_segments(
    command: &str,
    pwsh: bool,
    cwd: &Path,
    protected: &[(PathBuf, PathBuf)],
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_SHELL_NESTING_DEPTH {
        return Err("nested shell depth limit exceeded".into());
    }
    for seg in scan_segments(command, pwsh) {
        for redir in &seg.redirects {
            check_protected_target(redir, cwd, protected, "redirection")?;
        }
        check_segment_tokens(&seg.tokens, cwd, protected, depth)?;
    }
    Ok(())
}

fn check_segment_tokens(
    tokens: &[SegToken],
    cwd: &Path,
    protected: &[(PathBuf, PathBuf)],
    depth: usize,
) -> Result<(), String> {
    let mut idx = 0usize;
    while idx < tokens.len() && !tokens[idx].quoted && is_env_assign(&tokens[idx].text) {
        idx += 1;
    }
    while idx < tokens.len() {
        let stem = command_stem(&tokens[idx].text);
        if WRAPPERS.contains(&stem.as_str()) {
            idx += 1;
            if stem == "env" {
                idx = skip_env_prefix(tokens, idx)?;
            } else {
                while idx < tokens.len() && tokens[idx].text.starts_with('-') {
                    let flag = tokens[idx].text.as_str();
                    idx += if matches!(
                        (stem.as_str(), flag),
                        ("nice", "-n" | "--adjustment") | ("exec", "-a")
                    ) {
                        2
                    } else {
                        1
                    };
                    if flag == "--" {
                        break;
                    }
                }
            }
            continue;
        }
        if matches!(
            stem.as_str(),
            "bash" | "sh" | "zsh" | "dash" | "ash" | "pwsh" | "powershell" | "cmd"
        ) && let Some(exec) = find_shell_exec_flag(&stem, tokens, idx + 1)?
        {
            match exec {
                ShellExec::EncodedPwsh(decoded) => {
                    check_segments(&decoded, true, cwd, protected, depth + 1)?;
                    return Ok(());
                }
                ShellExec::Plain {
                    inner_pwsh,
                    join_trailing_args,
                    inline_arg,
                    inline_quoted,
                    rest_start,
                } => {
                    let rest = tokens.get(rest_start..).unwrap_or_default();
                    if let Some(inline) = inline_arg {
                        check_segments(inline, inner_pwsh, cwd, protected, depth + 1)?;
                        if !rest.is_empty() && (join_trailing_args || !inline_quoted) {
                            if join_trailing_args {
                                let mut joined = String::from(inline);
                                for tok in rest {
                                    joined.push(' ');
                                    joined.push_str(&tok.text);
                                }
                                check_segments(&joined, inner_pwsh, cwd, protected, depth + 1)?;
                            }
                            let mut combined = Vec::with_capacity(rest.len() + 1);
                            combined.push(SegToken {
                                text: inline.to_string(),
                                quoted: false,
                            });
                            combined.extend(rest.iter().cloned());
                            check_segment_tokens(&combined, cwd, protected, depth + 1)?;
                        }
                        return Ok(());
                    }
                    if let Some(script) = rest.first() {
                        check_segments(&script.text, inner_pwsh, cwd, protected, depth + 1)?;
                        if rest.len() > 1 && (join_trailing_args || !script.quoted) {
                            if join_trailing_args {
                                let joined = rest
                                    .iter()
                                    .map(|tok| tok.text.as_str())
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                check_segments(&joined, inner_pwsh, cwd, protected, depth + 1)?;
                            }
                            check_segment_tokens(rest, cwd, protected, depth + 1)?;
                        }
                        return Ok(());
                    }
                }
            }
        }
        break;
    }
    if idx >= tokens.len() {
        return Ok(());
    }
    let cmd = command_stem(&tokens[idx].text);
    if PRINT_OR_SEARCH.contains(&cmd.as_str()) {
        return Ok(());
    }
    let args = &tokens[idx + 1..];
    check_git_rules(&cmd, args)?;
    check_destructive_ops(&cmd, args)?;
    check_system_and_publish(&cmd, args)?;
    check_write_delete_targets(&cmd, args, cwd, protected)
}

const fn policy_dialect(pwsh: bool) -> QuoteDialect {
    if pwsh {
        QuoteDialect::Pwsh
    } else {
        QuoteDialect::Bash
    }
}

fn scan_segments(input: &str, pwsh: bool) -> Vec<Segment> {
    let dialect = policy_dialect(pwsh);
    let chars: Vec<char> = input.chars().collect();
    let (mut out, mut seg, mut tok, mut tok_q, mut quote, mut i) = (
        Vec::new(),
        Segment::default(),
        String::new(),
        false,
        None::<QuoteMode>,
        0usize,
    );
    let push_tok = |seg: &mut Segment, tok: &mut String, q: &mut bool| {
        if !tok.is_empty() || *q {
            seg.tokens.push(SegToken {
                text: std::mem::take(tok),
                quoted: *q,
            });
            *q = false;
        }
    };
    let end_seg = |out: &mut Vec<Segment>, seg: &mut Segment, tok: &mut String, q: &mut bool| {
        push_tok(seg, tok, q);
        if !seg.tokens.is_empty() || !seg.redirects.is_empty() {
            out.push(std::mem::take(seg));
        }
    };
    while i < chars.len() {
        if step_quote_chars(&chars, &mut i, &mut quote, &mut tok, dialect) {
            continue;
        }
        let ch = chars[i];
        if let Some((mode, open_len)) = try_open_quote(ch, chars.get(i + 1).copied(), dialect) {
            (quote, tok_q, i) = (Some(mode), true, i + open_len);
        } else if pwsh && ch == '`' && i + 1 < chars.len() {
            tok.push(chars[i + 1]);
            i += 2;
        } else if !pwsh && ch == '\\' && i + 1 < chars.len() {
            let n = chars[i + 1];
            if matches!(n, '\n' | '\r') {
                i += if n == '\r' && chars.get(i + 2) == Some(&'\n') {
                    3
                } else {
                    2
                };
            } else if matches!(
                n,
                ' ' | '\t'
                    | ';'
                    | '&'
                    | '|'
                    | '<'
                    | '>'
                    | '"'
                    | '\''
                    | '\\'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '`'
                    | '#'
                    | '$'
            ) {
                tok.push(n);
                i += 2;
            } else {
                tok.push(ch);
                i += 1;
            }
        } else if ch == '#' && tok.is_empty() {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if pwsh && ch == '<' && chars.get(i + 1) == Some(&'#') && tok.is_empty() {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '#' && chars[i + 1] == '>') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
        } else if ch == '>' {
            if tok_q || !matches!(tok.as_str(), "1" | "2" | "&" | "*") {
                push_tok(&mut seg, &mut tok, &mut tok_q);
            }
            tok.clear();
            tok_q = false;
            i += 1 + usize::from(matches!(chars.get(i + 1), Some('>' | '|')));
            while i < chars.len() && matches!(chars[i], ' ' | '\t') {
                i += 1;
            }
            if chars.get(i) == Some(&'&') && chars.get(i + 1).is_some_and(char::is_ascii_digit) {
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            } else if let Some((target, next_i)) = read_redirect_target(&chars, i, pwsh) {
                seg.redirects.push(target);
                i = next_i;
            }
        } else if ch == '$' && chars.get(i + 1) == Some(&'(') {
            if tok == "$" {
                tok.clear();
            }
            end_seg(&mut out, &mut seg, &mut tok, &mut tok_q);
            i += 2;
        } else if matches!(ch, '\n' | '\r' | ';')
            || (!pwsh && ch == '`')
            || matches!(ch, '(' | ')')
            || (ch == '{' && tok.is_empty() && chars.get(i + 1) != Some(&'}'))
            || (ch == '}' && !tok.contains('{'))
        {
            end_seg(&mut out, &mut seg, &mut tok, &mut tok_q);
            i += 1;
        } else if ch == '&' || ch == '|' {
            if ch == '&' && chars.get(i + 1) == Some(&'>') && tok.is_empty() {
                tok.push('&');
                i += 1;
                continue;
            }
            let dbl =
                (chars.get(i + 1) == Some(&ch)) || (ch == '|' && chars.get(i + 1) == Some(&'&'));
            end_seg(&mut out, &mut seg, &mut tok, &mut tok_q);
            i += if dbl { 2 } else { 1 };
        } else if ch.is_whitespace() {
            push_tok(&mut seg, &mut tok, &mut tok_q);
            i += 1;
        } else {
            tok.push(ch);
            i += 1;
        }
    }
    end_seg(&mut out, &mut seg, &mut tok, &mut tok_q);
    out
}

fn read_redirect_target(chars: &[char], mut i: usize, pwsh: bool) -> Option<(String, usize)> {
    let dialect = policy_dialect(pwsh);
    let (mut target, mut quote) = (String::new(), None::<QuoteMode>);
    while i < chars.len() {
        if step_quote_chars(chars, &mut i, &mut quote, &mut target, dialect) {
            continue;
        }
        let ch = chars[i];
        if let Some((mode, open_len)) = try_open_quote(ch, chars.get(i + 1).copied(), dialect) {
            quote = Some(mode);
            i += open_len;
        } else if ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '>' | '<' | ')') {
            break;
        } else {
            target.push(ch);
            i += 1;
        }
    }
    (!target.is_empty()).then_some((target, i))
}

fn command_stem(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(stripped) = base.strip_suffix(ext) {
            return stripped.to_string();
        }
    }
    base
}

fn is_env_assign(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn skip_env_prefix(tokens: &[SegToken], mut idx: usize) -> Result<usize, String> {
    while idx < tokens.len() {
        let t = &tokens[idx].text;
        if t.starts_with("-S") || t == "--split-string" || t.starts_with("--split-string=") {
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

fn has_posix_flag(args: &[SegToken], short: char, long: &str) -> bool {
    args.iter().any(|t| {
        t.text == long
            || (t.text.starts_with('-')
                && !t.text.starts_with("--")
                && t.text[1..].chars().any(|c| c.eq_ignore_ascii_case(&short)))
    })
}

fn has_pwsh_flag(args: &[SegToken], flag: &str) -> bool {
    args.iter().any(|t| {
        let l = t.text.to_ascii_lowercase();
        l == flag || l.starts_with(&format!("{flag}:"))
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

fn check_git_rules(cmd: &str, args: &[SegToken]) -> Result<(), String> {
    if cmd != "git" {
        return Ok(());
    }
    let mut i = 0usize;
    while i < args.len() {
        let t = &args[i].text;
        if GIT_ARG_FLAGS.contains(&t.as_str()) {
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
        "push" | "filter-branch" | "filter-repo" => Err(format!("git {sub}")),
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
        _ => Ok(()),
    }
}

fn check_destructive_ops(cmd: &str, args: &[SegToken]) -> Result<(), String> {
    if cmd == "rm"
        && ((has_posix_flag(args, 'r', "--recursive") && has_posix_flag(args, 'f', "--force"))
            || (has_pwsh_flag(args, "-recurse") && has_pwsh_flag(args, "-force")))
    {
        return Err("recursive forced delete (rm)".into());
    }
    if matches!(cmd, "remove-item" | "ri" | "del" | "erase" | "rd" | "rmdir")
        && has_pwsh_flag(args, "-recurse")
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

fn is_publish(cmd: &str, args: &[SegToken]) -> bool {
    let mut tokens = args.iter().map(|token| token.text.as_str());
    while let Some(arg) = tokens.next() {
        match (cmd, arg) {
            (
                "npm",
                "-w" | "--workspace" | "--registry" | "--prefix" | "--userconfig" | "--tag"
                | "--access" | "--loglevel" | "--cache",
            )
            | (
                "cargo",
                "--manifest-path" | "--config" | "--color" | "--target-dir" | "--registry" | "-Z"
                | "-C",
            ) => {
                tokens.next();
            }
            ("cargo", toolchain) if toolchain.starts_with('+') => {}
            (_, flag) if flag.starts_with('-') => {}
            _ => return arg == "publish",
        }
    }
    false
}

fn check_system_and_publish(cmd: &str, args: &[SegToken]) -> Result<(), String> {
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
        "npm" | "cargo" if is_publish(cmd, args) => Err(format!("{cmd} publish")),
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

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
