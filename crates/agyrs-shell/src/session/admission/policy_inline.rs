//! Inline script policy inspection, `ANTIGRAVITY_*` token guards, and POSIX positional expansion.

use super::policy::SegToken;
use super::policy_targets::check_protected_target;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScriptLang {
    Python,
    Js,
    Ruby,
    Perl,
    Php,
}

static SCRIPT_EXEC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\bsubprocess\b",
        r"|\bos\s*\.\s*(?:system|popen|exec[lv]p?e?|spawn[lv]p?e?|startfile)\b",
        r"|\b(?:posix|nt)\s*\.\s*(?:system|popen|exec[lv]p?e?|spawn[lv]p?e?)\b",
        r"|\bpty\s*\.\s*spawn\b",
        r"|\basyncio\s*\.\s*create_subprocess_(?:exec|shell)\b",
        r"|\bchild_process\b",
        r"|\bspawn_sync\b",
        r"|\bDeno\s*\.\s*(?:Command|run)\b",
        r"|\bBun\s*\.\s*(?:spawn|spawnSync)\b",
        r"|\bBun\s*\.\s*\$\s*`",
        r"|\b(?:execSync|execFileSync|execFile|spawnSync)\s*\(",
        r"|\bOpen3\b",
        r"|\bKernel\s*\.\s*(?:exec|system|spawn)\b",
        r"|\bProcess\s*\.\s*(?:spawn|exec)\b",
        r"|\bIO\s*\.\s*popen\b",
        r"|(?:^|[^.\w])(?:system|exec)\s*\(",
        r#"|(?m:(?:^|[;&|]\s*)(?:system|exec)\s+['"])"#,
        r"|\b(?:proc_open|shell_exec|passthru|pcntl_exec|popen)\s*\(",
    ))
    .expect("valid static script exec regex")
});

static RUBY_EXEC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"%x[\(\[\{<\|/!]").expect("valid static ruby exec regex"));

static SCRIPT_DESTRUCTIVE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\bshutil\s*\.\s*rmtree\b",
        r"|\brmtree\s*\(",
        r"|\bos\s*\.\s*(?:remove|unlink|rmdir|removedirs)\b",
        r"|\bPath\s*\([^)]*\)\s*\.\s*(?:unlink|rmdir)\b",
        r"|\.\s*(?:unlink|rmdir)\s*\(",
        r"|(?:^|[^.\w])(?:unlink|rmdir)\s*\(",
        r"|\b(?:rmSync|rmdirSync|unlinkSync)\b",
        r"|\bfs\s*\.\s*(?:promises\s*\.\s*)?(?:rm|rmdir|unlink)\s*\(",
        r"|\bDeno\s*\.\s*remove(?:Sync)?\b",
        r"|\bFileUtils\s*\.\s*(?:rm_rf|rm_r|remove_dir|remove_entry|remove_entry_secure)\b",
        r"|\bFile\s*\.\s*(?:delete|unlink)\b",
        r"|\bDir\s*\.\s*(?:rmdir|delete|unlink)\b",
        r"|\bremove_tree\s*\(",
        r"|(?i:\bgit\s+push\b)",
        r"|(?i:\breset\s+--hard\b)",
        r"|(?i:\bgit\s+clean\s+-[a-z]*f)",
    ))
    .expect("valid static script destructive regex")
});

static SCRIPT_WRITE_OP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\.\s*(?:write(?:_text|_bytes|lines)?|truncate|touch|rename|chmod)\s*\(",
        r"|\bPath\s*\([^)]*\)\s*\.\s*replace\s*\(",
        r"|\bshutil\s*\.\s*(?:copy|copy2|copyfile|copytree|move)\b",
        r"|\bos\s*\.\s*(?:replace|rename|renames|chmod|truncate|open)\b",
        r"|\b(?:writeFileSync|writeFile|appendFileSync|appendFile|createWriteStream|copyFileSync|copyFile|renameSync|chmodSync|truncateSync|writeTextFile|writeTextFileSync)\s*\(",
        r"|\bBun\s*\.\s*write\s*\(",
        r"|\bFile\s*\.\s*(?:write|open|chmod|rename|truncate)\b",
        r"|\bFileUtils\s*\.\s*(?:cp|mv|chmod|touch|install)\b",
        r"|\b(?:file_put_contents|fwrite|fputs|chmod|rename|copy|touch)\s*\(",
    ))
    .expect("valid static script write op regex")
});

static SCRIPT_OPEN_WRITE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"\bopen\s*\([^);\n]*(?:,\s*(?:mode\s*=\s*)?['"][rbtU]*[wax+][rbtU+]*['"]|['"]\s*(?:>>?|\+<|\+>))"#,
    )
    .expect("valid static script open write regex")
});

fn ends_with_env_dot(bytes: &[u8], dot_after: usize) -> bool {
    const ENV_DOT: &[u8] = b"env.";
    if dot_after < ENV_DOT.len() {
        return false;
    }
    let start = dot_after - ENV_DOT.len();
    if !bytes[start..dot_after].eq_ignore_ascii_case(ENV_DOT) {
        return false;
    }
    start == 0 || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'_')
}

pub(super) fn check_antigravity_env_ref(text: &str) -> Result<(), String> {
    const PREFIX: &[u8] = b"antigravity_";
    let bytes = text.as_bytes();
    if bytes.len() <= PREFIX.len() {
        return Ok(());
    }
    let mut i = 0usize;
    while i + PREFIX.len() < bytes.len() {
        if bytes[i..i + PREFIX.len()].eq_ignore_ascii_case(PREFIX)
            && bytes[i + PREFIX.len()].is_ascii_alphanumeric()
        {
            let prev_blocked = if i == 0 {
                false
            } else {
                let prev = bytes[i - 1];
                if prev == b'.' {
                    !ends_with_env_dot(bytes, i)
                } else {
                    prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'/' | b'\\' | b'-')
                }
            };
            if !prev_blocked {
                return Err("ANTIGRAVITY_* host token access".into());
            }
        }
        i += 1;
    }
    Ok(())
}

pub(super) fn contains_shell_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = word.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let before_ok = i == 0 || !is_word(bytes[i - 1]);
            let after_ok = i + needle.len() == bytes.len() || !is_word(bytes[i + needle.len()]);
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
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

pub(super) fn extract_inline_scripts(
    cmd: &str,
    args: &[SegToken],
) -> Option<(ScriptLang, Vec<String>)> {
    if matches!(cmd, "python" | "python2" | "python3" | "pythonw" | "py")
        || cmd.strip_prefix("python").is_some_and(|rest| {
            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        })
    {
        return extract_python_inline(args).map(|code| (ScriptLang::Python, vec![code]));
    }
    match cmd {
        "node" | "nodejs" | "bun" => extract_node_like_inline(args),
        "deno" => extract_deno_inline(args),
        "ruby" => extract_short_flag_inline(
            args,
            ScriptLang::Ruby,
            &["-e"],
            &["-I", "-r", "-C", "-E", "-F", "-K", "-W"],
            false,
        ),
        "perl" => extract_short_flag_inline(
            args,
            ScriptLang::Perl,
            &["-e", "-E"],
            &["-I", "-M", "-m", "-f", "-C", "-x"],
            true,
        ),
        "php" => extract_short_flag_inline(
            args,
            ScriptLang::Php,
            &["-r", "-R", "-B", "-E"],
            &["-c", "-d", "-z", "--define", "--ini"],
            false,
        ),
        _ => None,
    }
}

fn extract_python_inline(args: &[SegToken]) -> Option<String> {
    let mut i = 0usize;
    while i < args.len() {
        let raw = args[i].text.as_str();
        if raw == "--" {
            break;
        }
        if raw == "-c" {
            return args.get(i + 1).map(|t| t.text.clone());
        }
        if matches!(raw, "-W" | "-X" | "--check-hash-based-pycs") {
            i += 2;
            continue;
        }
        if raw.starts_with("-m") {
            break;
        }
        if raw.starts_with("-W") || raw.starts_with("-X") || raw.starts_with("--") {
            i += 1;
            continue;
        }
        if let Some(cluster) = raw.strip_prefix('-')
            && !cluster.is_empty()
        {
            if let Some(c_pos) = cluster.find('c') {
                let prefix = &cluster[..c_pos];
                if prefix.bytes().all(|b| b.is_ascii_alphabetic()) {
                    let tail = &cluster[c_pos + 1..];
                    if !tail.is_empty() {
                        return Some(tail.to_owned());
                    }
                    return args.get(i + 1).map(|t| t.text.clone());
                }
                break;
            }
            i += 1;
            continue;
        }
        break;
    }
    None
}

fn extract_node_like_inline(args: &[SegToken]) -> Option<(ScriptLang, Vec<String>)> {
    let mut scripts = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let raw = args[i].text.as_str();
        if raw == "--" {
            break;
        }
        if matches!(raw, "-e" | "--eval" | "-p" | "--print") {
            if let Some(code) = args.get(i + 1) {
                scripts.push(code.text.clone());
            }
            i += 2;
            continue;
        }
        if let Some(code) = raw
            .strip_prefix("--eval=")
            .or_else(|| raw.strip_prefix("--print="))
        {
            scripts.push(code.to_owned());
            i += 1;
            continue;
        }
        if matches!(
            raw,
            "-r" | "--require"
                | "--import"
                | "--loader"
                | "--experimental-loader"
                | "--input-type"
                | "--max-old-space-size"
                | "--env-file"
                | "--env-file-if-exists"
                | "-C"
                | "--conditions"
                | "--title"
                | "--config"
                | "--cwd"
                | "--preload"
        ) {
            i += 2;
            continue;
        }
        if !raw.starts_with("--")
            && let Some(cluster) = raw.strip_prefix('-')
            && matches!(cluster, "pe" | "ep")
        {
            if let Some(code) = args.get(i + 1) {
                scripts.push(code.text.clone());
            }
            i += 2;
            continue;
        }
        if raw.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    (!scripts.is_empty()).then_some((ScriptLang::Js, scripts))
}

fn extract_deno_inline(args: &[SegToken]) -> Option<(ScriptLang, Vec<String>)> {
    let mut scripts = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let raw = args[i].text.as_str();
        if raw == "--" {
            break;
        }
        if raw == "eval" {
            i += 1;
            while i < args.len() {
                let sub = args[i].text.as_str();
                if sub == "--" {
                    if let Some(code) = args.get(i + 1) {
                        scripts.push(code.text.clone());
                    }
                    break;
                }
                if matches!(
                    sub,
                    "--ext" | "--config" | "-c" | "--import-map" | "--lock" | "--v8-flags"
                ) {
                    i += 2;
                    continue;
                }
                if sub.starts_with('-') {
                    i += 1;
                    continue;
                }
                scripts.push(sub.to_owned());
                break;
            }
            break;
        }
        if matches!(raw, "-e" | "--eval") {
            if let Some(code) = args.get(i + 1) {
                scripts.push(code.text.clone());
            }
            i += 2;
            continue;
        }
        if let Some(code) = raw.strip_prefix("--eval=") {
            scripts.push(code.to_owned());
            i += 1;
            continue;
        }
        if raw.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    (!scripts.is_empty()).then_some((ScriptLang::Js, scripts))
}

fn extract_short_flag_inline(
    args: &[SegToken],
    lang: ScriptLang,
    inline_flags: &[&str],
    val_flags: &[&str],
    perl_cluster: bool,
) -> Option<(ScriptLang, Vec<String>)> {
    let mut scripts = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let raw = args[i].text.as_str();
        if raw == "--" {
            break;
        }
        if inline_flags.contains(&raw) {
            if let Some(code) = args.get(i + 1) {
                scripts.push(code.text.clone());
            }
            i += 2;
            continue;
        }
        if let Some(code) = inline_flags
            .iter()
            .find_map(|prefix| raw.strip_prefix(prefix))
        {
            scripts.push(code.to_owned());
            i += 1;
            continue;
        }
        if val_flags.contains(&raw) {
            i += 2;
            continue;
        }
        if perl_cluster
            && !raw.starts_with("--")
            && let Some(cluster) = raw.strip_prefix('-')
            && !cluster.is_empty()
            && !cluster.starts_with(['I', 'M', 'm', 'f', 'C', 'x'])
            && cluster.ends_with(['e', 'E'])
            && cluster.bytes().all(|b| b.is_ascii_alphabetic())
        {
            if let Some(code) = args.get(i + 1) {
                scripts.push(code.text.clone());
            }
            i += 2;
            continue;
        }
        if raw.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    (!scripts.is_empty()).then_some((lang, scripts))
}

fn extract_script_literals(script: &str) -> Vec<String> {
    let chars: Vec<char> = script.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if matches!(ch, '"' | '\'' | '`') {
            let triple =
                ch != '`' && chars.get(i + 1) == Some(&ch) && chars.get(i + 2) == Some(&ch);
            i += if triple { 3 } else { 1 };
            let mut buf = String::new();
            while i < chars.len() {
                if triple {
                    if chars[i] == ch
                        && chars.get(i + 1) == Some(&ch)
                        && chars.get(i + 2) == Some(&ch)
                    {
                        i += 3;
                        break;
                    }
                } else if chars[i] == ch {
                    i += 1;
                    break;
                }
                if chars[i] == '\\' && i + 1 < chars.len() {
                    let next = chars[i + 1];
                    if next == '\\' || next == ch {
                        buf.push(next);
                        i += 2;
                        continue;
                    }
                }
                buf.push(chars[i]);
                i += 1;
            }
            if !buf.is_empty() {
                out.push(buf);
            }
        } else {
            i += 1;
        }
    }
    out
}

fn is_sensitive_script_write_literal(lit: &str) -> bool {
    let norm = lit.trim().replace('\\', "/").to_ascii_lowercase();
    if norm.is_empty() {
        return false;
    }
    if norm
        .split('/')
        .any(|seg| matches!(seg, ".ssh" | ".git" | ".gitconfig"))
        || norm.contains(".gemini/config")
    {
        return true;
    }
    norm == "c:/windows"
        || norm.starts_with("c:/windows/")
        || norm.starts_with("c:/program files/")
        || norm.starts_with("c:/programdata/")
        || norm.starts_with("%systemroot%")
        || norm.starts_with("%windir%")
        || norm == "/etc"
        || norm.starts_with("/etc/")
        || norm.starts_with("/usr/bin/")
        || norm.starts_with("/bin/")
        || norm.starts_with("/sbin/")
}

pub(super) fn check_inline_script(
    script: &str,
    lang: ScriptLang,
    cwd: &Path,
    protected: &[(PathBuf, PathBuf)],
) -> Result<(), String> {
    check_antigravity_env_ref(script)?;
    if SCRIPT_EXEC_RE.is_match(script)
        || (lang == ScriptLang::Ruby && RUBY_EXEC_RE.is_match(script))
        || (matches!(lang, ScriptLang::Ruby | ScriptLang::Perl | ScriptLang::Php)
            && script.contains('`'))
    {
        return Err("inline script subprocess execution".into());
    }
    if SCRIPT_DESTRUCTIVE_RE.is_match(script) {
        return Err("inline script destructive operation".into());
    }
    if SCRIPT_WRITE_OP_RE.is_match(script) || SCRIPT_OPEN_WRITE_RE.is_match(script) {
        for lit in extract_script_literals(script) {
            if is_sensitive_script_write_literal(&lit) {
                return Err(format!(
                    "inline script write targeting protected path '{lit}'"
                ));
            }
            check_protected_target(&lit, cwd, protected, "inline script write")?;
        }
    }
    Ok(())
}
