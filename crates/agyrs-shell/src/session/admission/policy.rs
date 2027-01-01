//! Lexical command-policy gate handing high-risk operations to the host for approval.

#[path = "policy_interactive.rs"]
mod interactive;

use super::policy_inline::{
    SUBPROCESS, SUBPROCESS_DENIED, ScriptLang, check_antigravity_env_ref, check_inline_script,
    contains_shell_word, extract_inline_scripts, is_python_command, python_invocation,
};
use super::policy_rules::{
    WRAPPERS, check_destructive_ops, check_git_rules, check_ripgrep_pre_flags,
    check_system_and_publish, skip_wrapper_prefix,
};
use super::policy_subshell::{
    ShellExec, expand_posix_positional, find_shell_exec_flag, has_posix_positional,
    is_dynamic_arg_sensitive_cmd, unescaped_cmd_script,
};
use super::policy_targets::{
    ProtectedRoot, check_protected_target, check_write_delete_targets, collect_protected_roots,
    is_pwsh_writer,
};
use crate::exec::Runtime;
use crate::shared::shell_lex::{QuoteDialect, QuoteMode, step_quote_chars, try_open_quote};
pub(super) use interactive::check_interactive_input;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub(super) struct SegToken {
    pub(super) text: String,
    pub(super) quoted: bool,
    pub(super) comma_after: bool,
}
#[derive(Default, Debug)]
struct Segment {
    tokens: Vec<SegToken>,
    redirects: Vec<String>,
    pwsh_writer: bool,
    pwsh_call: bool,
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
const MAX_RECURSION_DEPTH: usize = 3;

fn check_depth(depth: usize) -> Result<(), String> {
    if depth > MAX_RECURSION_DEPTH {
        return Err("nested shell depth limit exceeded".into());
    }
    Ok(())
}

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
            "bash" | "sh" | "zsh" | "dash" | "ash" | "pwsh" | "powershell" | "cmd"
        )
    {
        return Err("native argv does not support shell interpreters or wrappers".into());
    }
    let tokens: Vec<_> = std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(|text| SegToken {
            text: text.to_owned(),
            quoted: true,
            comma_after: false,
        })
        .collect();
    check_segment_tokens(
        &tokens,
        false,
        cwd,
        &collect_protected_roots(cwd, read_only_dirs, args),
        0,
    )
}

pub(in crate::session) fn check_command_policy(
    command: &str,
    runtime: Runtime,
    cwd: &Path,
    read_only_dirs: &[PathBuf],
) -> Result<(), String> {
    let protected = collect_protected_roots(cwd, read_only_dirs, &[command]);
    if runtime == Runtime::Python {
        return check_inline_script(command, ScriptLang::Python, cwd, &protected, 0, true);
    }
    check_segments(command, runtime == Runtime::Pwsh, cwd, &protected, 0)
}

fn check_segments(
    command: &str,
    pwsh: bool,
    cwd: &Path,
    protected: &[ProtectedRoot],
    depth: usize,
) -> Result<(), String> {
    check_depth(depth)?;
    check_antigravity_env_ref(command)?;
    for seg in scan_segments(command, pwsh) {
        for redir in &seg.redirects {
            check_protected_target(redir, cwd, protected, "redirection")?;
        }
        check_segment_tokens(&seg.tokens, pwsh, cwd, protected, depth)?;
    }
    Ok(())
}

fn check_segment_tokens(
    tokens: &[SegToken],
    pwsh: bool,
    cwd: &Path,
    protected: &[ProtectedRoot],
    depth: usize,
) -> Result<(), String> {
    check_depth(depth)?;
    for tok in tokens {
        check_antigravity_env_ref(&tok.text)?;
    }
    let mut idx = 0usize;
    while idx < tokens.len() && !tokens[idx].quoted && is_env_assign(&tokens[idx].text) {
        idx += 1;
    }
    while idx < tokens.len() {
        let stem = command_stem(&tokens[idx].text);
        if stem == "wsl" {
            return match &tokens[idx + 1..] {
                [query] if matches!(query.text.as_str(), "--list" | "--status" | "--version") => {
                    Ok(())
                }
                _ => Err("wsl command execution".into()),
            };
        }
        if WRAPPERS.contains(&stem.as_str()) {
            idx = skip_wrapper_prefix(&stem, tokens, idx + 1)?;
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
                    if stem == "cmd"
                        && let Some(script) = unescaped_cmd_script(inline_arg, rest)
                    {
                        check_segments(&script, false, cwd, protected, depth + 1)?;
                    }
                    // Normalize attached and separate -c arguments before inspecting
                    // the script, joined command and any positional expansions.
                    let combined;
                    let (command, quoted) = if let Some(inline) = inline_arg {
                        let first = SegToken {
                            text: inline.to_owned(),
                            quoted: false,
                            comma_after: false,
                        };
                        combined = std::iter::once(first)
                            .chain(rest.iter().cloned())
                            .collect::<Vec<_>>();
                        (combined.as_slice(), inline_quoted)
                    } else if let Some(first) = rest.first() {
                        (rest, first.quoted)
                    } else {
                        break;
                    };
                    let script = &command[0].text;
                    check_segments(script, inner_pwsh, cwd, protected, depth + 1)?;
                    if command.len() == 1 {
                        return Ok(());
                    }
                    if quoted && !join_trailing_args {
                        return check_quoted_subshell_positional(
                            script,
                            &command[1..],
                            inner_pwsh,
                            cwd,
                            protected,
                            depth + 1,
                        );
                    }
                    if join_trailing_args {
                        let joined = command
                            .iter()
                            .map(|t| t.text.as_str())
                            .collect::<Vec<_>>()
                            .join(" ");
                        check_segments(&joined, inner_pwsh, cwd, protected, depth + 1)?;
                    }
                    return check_segment_tokens(command, inner_pwsh, cwd, protected, depth + 1);
                }
            }
        }
        break;
    }
    if idx >= tokens.len() {
        return Ok(());
    }
    let program = &tokens[idx].text;
    let cmd = if pwsh
        && (program.eq_ignore_ascii_case("saps") || program.eq_ignore_ascii_case("start"))
    {
        "start-process".to_owned()
    } else {
        command_stem(program)
    };
    let args = &tokens[idx + 1..];
    if matches!(cmd.as_str(), "printenv" | "set" | "export" | "unset")
        && args.iter().any(|arg| {
            arg.text
                .get(.."ANTIGRAVITY_".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ANTIGRAVITY_"))
        })
    {
        return Err("ANTIGRAVITY_* host token access".into());
    }
    if matches!(cmd.as_str(), "iex" | "invoke-expression") {
        return Err("dynamic PowerShell Invoke-Expression".into());
    }
    if cmd == "find" {
        let mut rest = args;
        while let Some((flag, tail)) = rest.split_first() {
            rest = tail;
            match flag.text.as_str() {
                "-delete" => return Err("find deletion".into()),
                "-exec" | "-execdir" | "-ok" | "-okdir" => {
                    let end = rest
                        .iter()
                        .position(|arg| matches!(arg.text.as_str(), ";" | "+"))
                        .unwrap_or(rest.len());
                    let nested = &rest[..end];
                    if depth >= MAX_RECURSION_DEPTH
                        || nested.first().is_none_or(|arg| arg.text.contains("{}"))
                    {
                        return Err("dynamic or deeply nested find command".into());
                    }
                    check_segment_tokens(nested, false, cwd, protected, depth + 1)?;
                    let program = command_stem(&nested[0].text);
                    if !PRINT_OR_SEARCH.contains(&program.as_str())
                        && !matches!(program.as_str(), "wc" | "stat" | "file" | "head" | "tail")
                    {
                        return Err("find command with dynamic targets".into());
                    }
                    rest = &rest[end..];
                }
                "-fprint" | "-fprint0" | "-fprintf" | "-fls" => {
                    if let Some(path) = rest.first() {
                        check_protected_target(&path.text, cwd, protected, "find")?;
                    }
                }
                _ => {}
            }
        }
    }
    if cmd == "eval" {
        if args
            .iter()
            .any(|t| t.text.contains('$') || t.text.contains('`'))
        {
            return Err("dynamic eval execution".into());
        }
        let joined = args
            .iter()
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if !joined.trim().is_empty() {
            check_segments(&joined, false, cwd, protected, depth + 1)?;
        }
        return Ok(());
    }
    if PRINT_OR_SEARCH.contains(&cmd.as_str()) {
        if matches!(cmd.as_str(), "rg" | "ripgrep") {
            check_ripgrep_pre_flags(args)?;
        }
        return Ok(());
    }
    if let Some((lang, scripts)) = extract_inline_scripts(&cmd, args) {
        for script in scripts {
            // The Windows py launcher can select another interpreter.
            check_inline_script(&script, lang, cwd, protected, depth, cmd != "py")?;
        }
    }
    check_git_rules(&cmd, args)?;
    check_destructive_ops(&cmd, args)?;
    check_system_and_publish(&cmd, args)?;
    check_write_delete_targets(&cmd, args, pwsh && is_pwsh_writer(program), cwd, protected)
}

pub(super) fn check_subprocess_argv(
    tokens: &[SegToken],
    cwd: &Path,
    protected: &[ProtectedRoot],
    depth: usize,
) -> Result<(), String> {
    // A nested Python -c is the only argument allowed to contain more
    // subprocess references. The same command gate parses it recursively.
    let program = &tokens[0].text;
    let stem = command_stem(program);
    let nested = is_python_command(&stem)
        .then(|| python_invocation(&tokens[1..]).code)
        .flatten();
    for token in tokens {
        // The borrowed code may start inside -cCODE. An equal trailing
        // argument is still data, not the code selected by python_invocation.
        let bytes = token.text.as_bytes().as_ptr_range();
        if SUBPROCESS.is_match(&token.text)
            && !nested.is_some_and(|code| bytes.contains(&code.as_ptr()))
        {
            return Err(SUBPROCESS_DENIED.into());
        }
    }
    check_segment_tokens(tokens, false, cwd, protected, depth + 1)?;
    // cmd and batch files re-parse the command line, even with shell=False.
    if stem == "cmd"
        || program.rsplit_once('.').is_some_and(|(_, ext)| {
            ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd")
        })
    {
        return Err(SUBPROCESS_DENIED.into());
    }
    if stem == "touch" {
        for arg in &tokens[1..] {
            check_protected_target(&arg.text, cwd, protected, "touch")?;
        }
    }
    Ok(())
}

fn check_quoted_subshell_positional(
    script: &str,
    trailing: &[SegToken],
    inner_pwsh: bool,
    cwd: &Path,
    protected: &[ProtectedRoot],
    depth: usize,
) -> Result<(), String> {
    if inner_pwsh {
        let low = script.to_ascii_lowercase();
        if contains_shell_word(&low, "iex") || contains_shell_word(&low, "invoke-expression") {
            return Err("dynamic PowerShell Invoke-Expression".into());
        }
        if low.contains("$args") {
            let joined = trailing
                .iter()
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            check_segments(&joined, true, cwd, protected, depth)?;
            let mut expanded = script.to_owned();
            for (idx, tok) in trailing.iter().enumerate() {
                let pat_l = format!("$args[{idx}]");
                let pat_u = format!("$ARGS[{idx}]");
                if expanded.contains(&pat_l) {
                    expanded = expanded.replace(&pat_l, &tok.text);
                }
                if expanded.contains(&pat_u) {
                    expanded = expanded.replace(&pat_u, &tok.text);
                }
            }
            let expanded = expanded.replace("$args", &joined).replace("$ARGS", &joined);
            check_segments(&expanded, true, cwd, protected, depth)?;
        }
        return Ok(());
    }
    if contains_shell_word(script, "eval") {
        return Err("dynamic eval execution".into());
    }
    if !has_posix_positional(script) {
        return Ok(());
    }
    if contains_shell_word(script, "shift") {
        return Err("dynamic positional shift in subshell".into());
    }
    let expanded = expand_posix_positional(script, trailing)?;
    check_segments(&expanded, false, cwd, protected, depth)?;
    for seg in scan_segments(&expanded, false) {
        let mut i = 0usize;
        while i < seg.tokens.len() && !seg.tokens[i].quoted && is_env_assign(&seg.tokens[i].text) {
            i += 1;
        }
        let Some(first) = seg.tokens.get(i) else {
            continue;
        };
        if first.text.contains('$') {
            return Err("dynamic command invocation in subshell".into());
        }
        let cmd = command_stem(&first.text);
        let rest = &seg.tokens[i + 1..];
        if !PRINT_OR_SEARCH.contains(&cmd.as_str())
            && is_dynamic_arg_sensitive_cmd(&cmd)
            && rest.iter().any(|t| t.text.contains('$'))
        {
            return Err(format!("dynamic shell expansion in {cmd}"));
        }
    }
    Ok(())
}

const fn policy_dialect(pwsh: bool) -> QuoteDialect {
    if pwsh {
        QuoteDialect::Pwsh
    } else {
        QuoteDialect::Bash
    }
}

fn scan_segments(input: &str, pwsh: bool) -> Vec<Segment> {
    let mut segments = tokenize_segments(input, pwsh, false);
    // Windows paths also reach this gate from native launch and nested cmd text.
    // Preserve their checks alongside Bash's interpretation of unquoted backslashes.
    if !pwsh && input.contains('\\') {
        segments.extend(tokenize_segments(input, false, true));
    }
    segments
}

fn tokenize_segments(input: &str, pwsh: bool, windows_paths: bool) -> Vec<Segment> {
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
            if pwsh && seg.tokens.is_empty() {
                seg.pwsh_writer = is_pwsh_writer(tok);
            }
            seg.tokens.push(SegToken {
                text: std::mem::take(tok),
                quoted: *q,
                comma_after: false,
            });
            *q = false;
        }
    };
    let end_seg = |out: &mut Vec<Segment>, seg: &mut Segment, tok: &mut String, q: &mut bool| {
        push_tok(seg, tok, q);
        if seg.pwsh_call || !seg.tokens.is_empty() || !seg.redirects.is_empty() {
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
        } else if seg.pwsh_writer
            && tok.is_empty()
            && !tok_q
            && matches!(ch, '@' | '(')
            && let Some((elements, next)) = read_pwsh_quoted_array(&chars, i)
        {
            seg.tokens.extend(elements);
            i = next;
        } else if seg.pwsh_writer && ch == ',' {
            // Only unquoted commas join elements of a single cmdlet argument.
            push_tok(&mut seg, &mut tok, &mut tok_q);
            if let Some(last) = seg.tokens.last_mut() {
                last.comma_after = true;
            }
            i += 1;
            while chars.get(i).is_some_and(|ch| ch.is_whitespace()) {
                i += 1;
            }
        } else if seg.pwsh_writer && ch == ':' && !tok_q && tok.starts_with('-') {
            // Keep the parameter separate from its (possibly quoted) argument.
            tok.push(':');
            push_tok(&mut seg, &mut tok, &mut tok_q);
            i += 1;
        } else if !pwsh && ch == '\\' && i + 1 < chars.len() {
            let n = chars[i + 1];
            if matches!(n, '\n' | '\r') {
                i += if n == '\r' && chars.get(i + 2) == Some(&'\n') {
                    3
                } else {
                    2
                };
            } else if !windows_paths || " \t;&|<>\"'\\(){}`#$".contains(n) {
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
            } else if let Some((target, next_i)) =
                read_redirect_target(&chars, i, pwsh, windows_paths)
            {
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
            seg.pwsh_call = pwsh && ch == '&' && !dbl;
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

// Accept only a list of quoted literals. Leave expressions and nested commands
// to the normal segment scanner instead of treating them as inert data.
fn read_pwsh_quoted_array(chars: &[char], mut i: usize) -> Option<(Vec<SegToken>, usize)> {
    i += usize::from(chars.get(i) == Some(&'@'));
    if chars.get(i) != Some(&'(') {
        return None;
    }
    i += 1;
    let mut elements = Vec::new();
    loop {
        while chars.get(i).is_some_and(|ch| ch.is_whitespace()) {
            i += 1;
        }
        let (mode, len) = try_open_quote(
            *chars.get(i)?,
            chars.get(i + 1).copied(),
            QuoteDialect::Pwsh,
        )?;
        i += len;
        let mut quote = Some(mode);
        let mut text = String::new();
        while i < chars.len()
            && step_quote_chars(chars, &mut i, &mut quote, &mut text, QuoteDialect::Pwsh)
        {}
        while chars.get(i).is_some_and(|ch| ch.is_whitespace()) {
            i += 1;
        }
        let comma_after = match chars.get(i)? {
            ',' => true,
            ')' => false,
            _ => return None,
        };
        elements.push(SegToken {
            text,
            quoted: true,
            comma_after,
        });
        i += 1;
        if !comma_after {
            return Some((elements, i));
        }
    }
}

fn read_redirect_target(
    chars: &[char],
    mut i: usize,
    pwsh: bool,
    windows_paths: bool,
) -> Option<(String, usize)> {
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
        } else if !pwsh && !windows_paths && ch == '\\' && i + 1 < chars.len() {
            target.push(chars[i + 1]);
            i += 2;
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

pub(super) fn is_env_assign(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
