//! Nested subshell command-flag inspection and PowerShell `-EncodedCommand` decoding.

use super::policy::SegToken;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

pub(super) enum ShellExec<'a> {
    Plain {
        inner_pwsh: bool,
        join_trailing_args: bool,
        inline_arg: Option<&'a str>,
        inline_quoted: bool,
        rest_start: usize,
    },
    EncodedPwsh(String),
}

pub(super) fn find_shell_exec_flag<'a>(
    stem: &str,
    tokens: &'a [SegToken],
    idx: usize,
) -> Result<Option<ShellExec<'a>>, String> {
    match stem {
        "pwsh" | "powershell" => find_pwsh_exec_flag(stem, tokens, idx),
        "cmd" => Ok(find_cmd_exec_flag(tokens, idx)),
        _ => Ok(find_posix_shell_exec_flag(tokens, idx)),
    }
}

fn is_pwsh_command_flag(name: &str) -> bool {
    !name.is_empty() && "command".starts_with(name)
}

fn is_pwsh_command_with_args_flag(name: &str) -> bool {
    name == "cwa" || (name.len() > "command".len() && "commandwithargs".starts_with(name))
}

fn is_pwsh_encoded_command_flag(name: &str) -> bool {
    name == "ec" || (!name.is_empty() && "encodedcommand".starts_with(name))
}

fn is_ps51_value_option(name: &str) -> bool {
    matches!(name, "ep" | "wd" | "if" | "of" | "ea")
        || (!name.is_empty()
            && ("windowstyle".starts_with(name) || "outputformat".starts_with(name)))
        || (name.len() >= 2
            && ("executionpolicy".starts_with(name)
                || "workingdirectory".starts_with(name)
                || "inputformat".starts_with(name)
                || "psconsolefile".starts_with(name)))
        || (name.len() >= 3 && "configurationname".starts_with(name))
        || (name.len() >= 8 && "encodedarguments".starts_with(name))
}

fn is_ps51_bool_option(name: &str) -> bool {
    name == "?"
        || (!name.is_empty()
            && ("sta".starts_with(name) || "mta".starts_with(name) || "help".starts_with(name)))
        || (name.len() >= 3
            && ("nologo".starts_with(name)
                || "noexit".starts_with(name)
                || "noprofile".starts_with(name)
                || "noninteractive".starts_with(name)
                || "importsystemmodules".starts_with(name)))
}

fn is_ps51_version_literal(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

fn is_pwsh_value_option(name: &str) -> bool {
    is_ps51_value_option(name)
        || (name.len() >= 2
            && ("custompipename".starts_with(name) || "settingsfile".starts_with(name)))
        || (name.len() >= 3 && "configurationfile".starts_with(name))
}

fn decode_pwsh_encoded_command(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("pwsh -EncodedCommand missing or empty payload".into());
    }
    let bytes = BASE64_STANDARD
        .decode(trimmed)
        .map_err(|_| "pwsh -EncodedCommand invalid base64 payload".to_string())?;
    if !bytes.len().is_multiple_of(2) {
        return Err("pwsh -EncodedCommand odd UTF-16LE byte length".into());
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    let decoded = String::from_utf16(&units)
        .map_err(|_| "pwsh -EncodedCommand invalid UTF-16LE payload".to_string())?;
    let stripped = decoded.trim_start_matches('\u{FEFF}');
    if stripped.contains('\0') {
        return Err("pwsh -EncodedCommand contains NUL byte".into());
    }
    if stripped.trim().is_empty() {
        return Err("pwsh -EncodedCommand blank decoded command".into());
    }
    if stripped.len() == decoded.len() {
        Ok(decoded)
    } else {
        Ok(stripped.to_string())
    }
}

fn strip_pwsh_switch_prefix(flag_low: &str) -> Option<&str> {
    if let Some(name) = flag_low.strip_prefix('-') {
        return Some(name);
    }
    flag_low
        .strip_prefix('/')
        .filter(|name| !name.contains('/'))
}

fn find_pwsh_exec_flag<'a>(
    stem: &str,
    tokens: &'a [SegToken],
    mut idx: usize,
) -> Result<Option<ShellExec<'a>>, String> {
    let start_idx = idx;
    let is_ps51 = stem == "powershell";
    let plain_from = |rest_start: usize| ShellExec::Plain {
        inner_pwsh: true,
        join_trailing_args: true,
        inline_arg: None,
        inline_quoted: false,
        rest_start,
    };
    while idx < tokens.len() {
        let raw = tokens[idx].text.as_str();
        let (flag_part, inline_val) = raw
            .split_once(':')
            .map_or((raw, None), |(f, v)| (f, Some(v)));
        let flag_low = flag_part.to_ascii_lowercase();
        if flag_low == "-" {
            return Err(format!("{stem} stdin command execution"));
        }
        if flag_low == "/" {
            return Ok(is_ps51.then(|| plain_from(idx)));
        }
        let terminator = flag_low == "--";
        let Some(name) = strip_pwsh_switch_prefix(&flag_low).filter(|_| !terminator) else {
            // Windows PowerShell defaults to command text. PowerShell Core defaults to a file.
            return Ok(is_ps51.then(|| plain_from(idx + usize::from(terminator))));
        };
        if !name.is_empty() && "file".starts_with(name) {
            return Ok(None);
        }
        let is_cmd = is_pwsh_command_flag(name);
        if is_cmd || is_pwsh_command_with_args_flag(name) {
            let stdin_cmd = inline_val == Some("-")
                || (inline_val.is_none() && tokens.get(idx + 1).is_some_and(|t| t.text == "-"));
            if stdin_cmd {
                return Err(format!("{stem} stdin command execution"));
            }
            return Ok(Some(ShellExec::Plain {
                inner_pwsh: true,
                join_trailing_args: is_cmd,
                inline_arg: inline_val.filter(|v| !v.is_empty()),
                inline_quoted: tokens[idx].quoted,
                rest_start: idx + 1,
            }));
        }
        if is_pwsh_encoded_command_flag(name) {
            let encoded = inline_val
                .filter(|v| !v.is_empty())
                .or_else(|| tokens.get(idx + 1).map(|t| t.text.as_str()))
                .ok_or_else(|| "pwsh -EncodedCommand missing payload".to_string())?;
            return Ok(Some(ShellExec::EncodedPwsh(decode_pwsh_encoded_command(
                encoded,
            )?)));
        }
        if is_ps51 {
            let is_first_version = idx == start_idx
                && !name.is_empty()
                && "version".starts_with(name)
                && inline_val.map_or_else(
                    || {
                        tokens
                            .get(idx + 1)
                            .is_some_and(|t| is_ps51_version_literal(&t.text))
                    },
                    is_ps51_version_literal,
                );
            if is_ps51_value_option(name) || is_first_version {
                idx += if inline_val.is_none() { 2 } else { 1 };
                continue;
            }
            if is_ps51_bool_option(name) {
                idx += 1;
                continue;
            }
            // Windows PowerShell 5.1 executes unrecognized switches and trailing arguments as -Command.
            return Ok(Some(plain_from(idx)));
        }
        let takes_next = inline_val.is_none() && is_pwsh_value_option(name);
        idx += if takes_next { 2 } else { 1 };
    }
    Ok(None)
}

fn find_posix_shell_exec_flag(tokens: &[SegToken], mut idx: usize) -> Option<ShellExec<'_>> {
    let mut seen_c = false;
    while idx < tokens.len() {
        let raw = tokens[idx].text.as_str();
        if matches!(raw, "--" | "-") {
            idx += 1;
            break;
        }
        if let Some(long) = raw.strip_prefix("--") {
            let opt_name = long.split_once('=').map_or(long, |(k, _)| k);
            if !opt_name.is_empty()
                && opt_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                idx += if matches!(long, "rcfile" | "init-file") {
                    2
                } else {
                    1
                };
                continue;
            }
            break;
        }
        if let Some(flags) = raw.strip_prefix(['-', '+'])
            && !flags.is_empty()
            && flags.bytes().all(|b| b.is_ascii_alphabetic())
        {
            if raw.starts_with('-') && flags.contains('c') {
                seen_c = true;
            }
            let val_args = flags.bytes().filter(|&b| matches!(b, b'o' | b'O')).count();
            idx += 1 + val_args;
            continue;
        }
        break;
    }
    (seen_c && idx < tokens.len()).then_some(ShellExec::Plain {
        inner_pwsh: false,
        join_trailing_args: false,
        inline_arg: None,
        inline_quoted: false,
        rest_start: idx,
    })
}

fn is_cmd_pre_switch(part: &str) -> bool {
    matches!(
        part,
        "a" | "u"
            | "d"
            | "q"
            | "s"
            | "x"
            | "y"
            | "e:on"
            | "e:off"
            | "f:on"
            | "f:off"
            | "v:on"
            | "v:off"
    ) || part.strip_prefix("t:").is_some_and(|hex| {
        (1..=2).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Check the spelling cmd sees after caret processing as well as the original text.
pub(super) fn unescaped_cmd_script(inline: Option<&str>, rest: &[SegToken]) -> Option<String> {
    let words = inline
        .into_iter()
        .chain(rest.iter().map(|arg| arg.text.as_str()));
    if !words.clone().any(|word| word.contains('^')) {
        return None;
    }
    Some(words.collect::<Vec<_>>().join(" ").replace('^', ""))
}

fn find_cmd_exec_flag(tokens: &[SegToken], mut idx: usize) -> Option<ShellExec<'_>> {
    while idx < tokens.len() {
        let raw = tokens[idx].text.as_str();
        let low = raw.to_ascii_lowercase();
        if !low.starts_with('/') {
            return None;
        }
        let mut offset = 0usize;
        while offset < raw.len() {
            if raw.as_bytes()[offset] != b'/' {
                break;
            }
            let seg_start = offset + 1;
            let rest_low = &low[seg_start..];
            let seg_end = rest_low.find('/').map_or(raw.len(), |rel| seg_start + rel);
            let part = &low[seg_start..seg_end];
            if matches!(part, "c" | "k" | "r") && seg_end == raw.len() {
                return Some(ShellExec::Plain {
                    inner_pwsh: false,
                    join_trailing_args: true,
                    inline_arg: None,
                    inline_quoted: false,
                    rest_start: idx + 1,
                });
            }
            if is_cmd_pre_switch(part) {
                offset = seg_end;
                continue;
            }
            if rest_low.starts_with(['c', 'k', 'r'])
                && let Some(inline) = raw.get(seg_start + 1..)
                && !inline.is_empty()
            {
                return Some(ShellExec::Plain {
                    inner_pwsh: false,
                    join_trailing_args: true,
                    inline_arg: Some(inline),
                    inline_quoted: tokens[idx].quoted,
                    rest_start: idx + 1,
                });
            }
            break;
        }
        idx += 1;
    }
    None
}

const DYNAMIC_ARG_SENSITIVE_CMDS: &[&str] = &[
    "git",
    "rm",
    "mv",
    "cp",
    "rmdir",
    "rd",
    "del",
    "erase",
    "unlink",
    "remove-item",
    "ri",
    "set-content",
    "out-file",
    "add-content",
    "ac",
    "clear-content",
    "clc",
    "new-item",
    "ni",
    "tee",
    "tee-object",
    "dd",
    "sed",
    "start-process",
    "npm",
    "pnpm",
    "yarn",
    "uv",
    "poetry",
    "dotnet",
    "docker",
    "cargo",
    "twine",
    "gh",
    "reg",
    "sc",
    "shred",
    "mkfs",
    "diskpart",
    "format",
    "wsl",
    "bash",
    "sh",
    "zsh",
    "dash",
    "ash",
    "pwsh",
    "powershell",
    "cmd",
    "python",
    "python3",
    "py",
    "node",
    "deno",
    "bun",
    "ruby",
    "perl",
    "php",
];

pub(super) fn is_dynamic_arg_sensitive_cmd(cmd: &str) -> bool {
    DYNAMIC_ARG_SENSITIVE_CMDS.contains(&cmd)
}

pub(super) fn has_posix_positional(script: &str) -> bool {
    let bytes = script.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'$' {
            let next = bytes[i + 1];
            if matches!(next, b'0'..=b'9' | b'@' | b'*') {
                return true;
            }
            if next == b'{'
                && let Some(&inner) = bytes.get(i + 2)
                && matches!(inner, b'0'..=b'9' | b'@' | b'*')
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn push_bash_dquote_escaped(out: &mut String, val: &str) {
    for ch in val.chars() {
        if matches!(ch, '"' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
}

fn push_expanded_arg(out: &mut String, val: &str, in_dquote: bool) {
    if in_dquote {
        push_bash_dquote_escaped(out, val);
    } else {
        out.push_str(val);
    }
}

fn push_expanded_all(out: &mut String, trailing: &[SegToken], in_dquote: bool, split_words: bool) {
    let Some(pos_args) = trailing.get(1..) else {
        return;
    };
    for (idx, tok) in pos_args.iter().enumerate() {
        if idx > 0 {
            if in_dquote && split_words {
                out.push_str("\" \"");
            } else {
                out.push(' ');
            }
        }
        push_expanded_arg(out, &tok.text, in_dquote);
    }
}

pub(super) fn expand_posix_positional(
    script: &str,
    trailing: &[SegToken],
) -> Result<String, String> {
    let bytes = script.as_bytes();
    let mut out = String::with_capacity(script.len() + 32);
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if !in_single
            && bytes[i] == b'\\'
            && i + 1 < bytes.len()
            && let Some(next_ch) = script[i + 1..].chars().next()
        {
            out.push('\\');
            out.push(next_ch);
            i += 1 + next_ch.len_utf8();
            continue;
        }
        if !in_double && bytes[i] == b'\'' {
            in_single = !in_single;
            out.push('\'');
            i += 1;
            continue;
        }
        if !in_single && bytes[i] == b'"' {
            in_double = !in_double;
            out.push('"');
            i += 1;
            continue;
        }
        if !in_single && bytes[i] == b'$' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next.is_ascii_digit() {
                let idx = usize::from(next - b'0');
                if let Some(tok) = trailing.get(idx) {
                    push_expanded_arg(&mut out, &tok.text, in_double);
                }
                i += 2;
                continue;
            }
            if matches!(next, b'@' | b'*') {
                push_expanded_all(&mut out, trailing, in_double, next == b'@');
                i += 2;
                continue;
            }
            if next == b'{'
                && let Some(&inner) = bytes.get(i + 2)
                && matches!(inner, b'0'..=b'9' | b'@' | b'*')
            {
                let Some(close_rel) = script[i + 2..].find('}') else {
                    return Err("dynamic parameter expansion in subshell".into());
                };
                let body = &script[i + 2..i + 2 + close_rel];
                if body.contains(['{', '$', '`']) {
                    return Err("dynamic parameter expansion in subshell".into());
                }
                if body == "@" || body == "*" {
                    push_expanded_all(&mut out, trailing, in_double, body == "@");
                } else {
                    let digits_len = body.bytes().take_while(u8::is_ascii_digit).count();
                    let Ok(idx) = body[..digits_len].parse::<usize>() else {
                        return Err("dynamic parameter expansion in subshell".into());
                    };
                    let mod_tail = &body[digits_len..];
                    if mod_tail.is_empty() {
                        if let Some(tok) = trailing.get(idx) {
                            push_expanded_arg(&mut out, &tok.text, in_double);
                        }
                    } else if let Some((colon, fallback)) = mod_tail
                        .strip_prefix(":-")
                        .or_else(|| mod_tail.strip_prefix(":="))
                        .map(|fb| (true, fb))
                        .or_else(|| {
                            mod_tail
                                .strip_prefix('-')
                                .or_else(|| mod_tail.strip_prefix('='))
                                .map(|fb| (false, fb))
                        })
                    {
                        match trailing.get(idx) {
                            Some(tok) if !colon || !tok.text.is_empty() => {
                                push_expanded_arg(&mut out, &tok.text, in_double);
                            }
                            _ => push_expanded_arg(&mut out, fallback, in_double),
                        }
                    } else {
                        return Err("dynamic parameter expansion in subshell".into());
                    }
                }
                i = i + 2 + close_rel + 1;
                continue;
            }
        }
        if let Some(ch) = script[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    Ok(out)
}
