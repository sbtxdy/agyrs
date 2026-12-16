//! Inline script policy inspection, `ANTIGRAVITY_*` token guards, and POSIX positional expansion.

use super::policy::SegToken;
use super::policy_targets::{ProtectedRoot, check_protected_target};
use agyrs_core::paths::{
    canonicalize_best_effort, has_windows_ntfs_ads, is_windows_reserved_device_path,
    rel_posix_under, resolve_checked_path,
};
use regex::Regex;
use std::path::Path;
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
        r"(?P<stdio>\bprocess\s*\.\s*std(?:out|err)\s*\.\s*write\s*\()",
        r"|\.\s*(?:write(?:_text|_bytes|lines)?|truncate|touch|rename|chmod)\s*\(",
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

static HOST_ENV_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:\$(?:\{[!#]?)?|\benv:[/\\]*",
        r#"|\b(?:env|environ|_env)\s*(?:\.\s*|[\[{]\s*['"]?)"#,
        r"|\b(?:getenv|getenvironmentvariable|(?:env|environ)\s*\.\s*(?:get|fetch|pop|setdefault))",
        r#"\s*\(\s*['"]?)antigravity_[a-z0-9_]"#,
        r"|%antigravity_[a-z0-9_]+(?:%|:)|!antigravity_[a-z0-9_]+(?:!|:)",
    ))
    .expect("valid host environment reference regex")
});

pub(super) fn check_antigravity_env_ref(text: &str) -> Result<(), String> {
    if HOST_ENV_REF_RE.is_match(text) {
        return Err("ANTIGRAVITY_* host token access".into());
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

pub(super) fn extract_inline_scripts(
    cmd: &str,
    args: &[SegToken],
) -> Option<(ScriptLang, Vec<String>)> {
    if is_python_command(cmd) {
        return python_invocation(args)
            .code
            .map(|code| (ScriptLang::Python, vec![code.to_owned()]));
    }
    match cmd {
        "node" | "nodejs" | "bun" => {
            let scripts = node_invocation(args).scripts;
            (!scripts.is_empty()).then_some((ScriptLang::Js, scripts))
        }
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

pub(super) fn is_python_command(cmd: &str) -> bool {
    matches!(cmd, "py" | "pythonw")
        || cmd
            .strip_prefix("python")
            .is_some_and(|version| version.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

#[derive(Default)]
pub(super) struct PythonInvocation<'a> {
    pub code: Option<&'a str>,
    pub script: Option<&'a str>,
    pub interactive: bool,
}

/// Both policy checks must stop at the same script boundary and skip values
/// consumed by interpreter options, including clustered short switches.
pub(super) fn python_invocation(args: &[SegToken]) -> PythonInvocation<'_> {
    let mut parsed = PythonInvocation::default();
    let mut words = args.iter().map(|t| t.text.as_str());
    'options: while let Some(raw) = words.next() {
        if raw == "--" {
            parsed.script = words.next();
            break;
        }
        if raw.starts_with("--") {
            match raw {
                "--check-hash-based-pycs" => {
                    words.next();
                }
                "--interactive" => parsed.interactive = true,
                _ => {}
            }
            continue;
        }
        let Some(flags) = raw.strip_prefix('-').filter(|s| !s.is_empty()) else {
            parsed.script = Some(raw);
            break;
        };
        for (i, flag) in flags.bytes().enumerate() {
            match flag {
                b'i' => parsed.interactive = true,
                b'c' => {
                    parsed.code = flags
                        .get(i + 1..)
                        .filter(|s| !s.is_empty())
                        .or_else(|| words.next());
                    break 'options;
                }
                b'm' => break 'options,
                b'W' | b'X' => {
                    if i + 1 == flags.len() {
                        words.next();
                    }
                    break;
                }
                _ => {}
            }
        }
    }
    parsed
}

#[derive(Default)]
pub(super) struct NodeInvocation<'a> {
    pub scripts: Vec<String>,
    pub script: Option<&'a str>,
    pub interactive: bool,
}

pub(super) fn node_invocation(args: &[SegToken]) -> NodeInvocation<'_> {
    let mut parsed = NodeInvocation::default();
    let mut i = 0usize;
    while i < args.len() {
        let raw = args[i].text.as_str();
        if raw == "--" {
            parsed.script = args.get(i + 1).map(|t| t.text.as_str());
            break;
        }
        if matches!(raw, "-i" | "--interactive") {
            parsed.interactive = true;
            i += 1;
            continue;
        }
        if matches!(raw, "-e" | "--eval" | "-p" | "--print") {
            if let Some(code) = args.get(i + 1) {
                parsed.scripts.push(code.text.clone());
            }
            i += 2;
            continue;
        }
        if let Some(code) = raw
            .strip_prefix("--eval=")
            .or_else(|| raw.strip_prefix("--print="))
        {
            parsed.scripts.push(code.to_owned());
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
            && !cluster.is_empty()
            && cluster.bytes().all(|b| matches!(b, b'i' | b'e' | b'p'))
        {
            if cluster.contains('i') {
                parsed.interactive = true;
            }
            if cluster.contains('e') || cluster.contains('p') {
                if let Some(code) = args.get(i + 1) {
                    parsed.scripts.push(code.text.clone());
                }
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if raw.starts_with('-') {
            i += 1;
            continue;
        }
        parsed.script = Some(raw);
        break;
    }
    parsed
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

// Only exempt a complete print statement with one non-interpolated literal.
fn prints_literal(script: &str, lang: ScriptLang) -> bool {
    let name = match lang {
        ScriptLang::Python | ScriptLang::Perl => "print",
        ScriptLang::Js => "console.log",
        ScriptLang::Ruby => "puts",
        ScriptLang::Php => "echo",
    };
    let statement = script.trim().trim_end_matches(';').trim_end();
    let Some(args) = statement.strip_prefix(name) else {
        return false;
    };
    let args = args.trim();
    let value = match args.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        Some(inner) => inner.trim(),
        None if matches!(lang, ScriptLang::Python | ScriptLang::Js) => return false,
        None => args,
    };
    let Some(quote @ ('\'' | '"')) = value.chars().next() else {
        return false;
    };
    if quote == '"' && !matches!(lang, ScriptLang::Python | ScriptLang::Js) {
        return false;
    }
    let mut chars = value[1..].chars();
    while let Some(ch) = chars.next() {
        if ch == quote {
            return chars.as_str().is_empty();
        }
        if ch == '\\' {
            chars.next();
        }
    }
    false
}

static SINGLE_PYTHON_REMOVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A\s*(?:import[ \t]+os\s*(?:;|\n)\s*)?os\s*\.\s*remove\s*\(\s*([rR]?)",
        r#"(?:'([^'\r\n]+)'|"([^"\r\n]+)")\s*\)\s*;?\s*\z"#,
    ))
    .expect("valid single Python remove regex")
});

fn check_single_remove(
    script: &str,
    cwd: &Path,
    protected: &[ProtectedRoot],
) -> Result<(), String> {
    let denied = || "inline script destructive operation".to_owned();
    let captures = SINGLE_PYTHON_REMOVE.captures(script).ok_or_else(denied)?;
    let value = captures
        .get(2)
        .or_else(|| captures.get(3))
        .ok_or_else(denied)?
        .as_str();
    // Reject ambiguous Python escapes instead of guessing which path they produce.
    let path = if captures[1].is_empty() {
        if value.replace("\\\\", "").contains('\\') {
            return Err(denied());
        }
        value.replace("\\\\", "\\")
    } else {
        value.to_owned()
    };
    if path.trim() != path
        || path.starts_with(['~', '/', '\\', '$', '%'])
        || path.ends_with(['/', '\\'])
        || path.contains(['*', '?'])
        || path.split(['/', '\\']).any(|part| part == "..")
        || is_windows_reserved_device_path(&path)
        || has_windows_ntfs_ads(&path)
        || is_sensitive_script_write_literal(&path)
    {
        return Err(denied());
    }
    let target = resolve_checked_path(&path, cwd).map_err(|_| denied())?;
    let inside = |root: &Path, target: &Path| {
        rel_posix_under(root, target).is_some_and(|relative| !relative.is_empty())
    };
    if !inside(cwd, &target)
        || !inside(
            &canonicalize_best_effort(cwd),
            &canonicalize_best_effort(&target),
        )
    {
        return Err(denied());
    }
    check_protected_target(&path, cwd, protected, "os.remove")
}

pub(super) fn check_inline_script(
    script: &str,
    lang: ScriptLang,
    cwd: &Path,
    protected: &[ProtectedRoot],
) -> Result<(), String> {
    check_antigravity_env_ref(script)?;
    if prints_literal(script, lang) {
        return Ok(());
    }
    if SCRIPT_EXEC_RE.is_match(script)
        || (lang == ScriptLang::Ruby && RUBY_EXEC_RE.is_match(script))
        || (matches!(lang, ScriptLang::Ruby | ScriptLang::Perl | ScriptLang::Php)
            && script.contains('`'))
    {
        return Err("inline script subprocess execution".into());
    }
    if SCRIPT_DESTRUCTIVE_RE.is_match(script) {
        if lang == ScriptLang::Python {
            return check_single_remove(script, cwd, protected);
        }
        return Err("inline script destructive operation".into());
    }
    // Skip only the stream call itself. Nested arguments and subsequent file writes still count.
    let writes = SCRIPT_WRITE_OP_RE.captures_iter(script).any(|op| {
        lang != ScriptLang::Js
            || op.name("stdio").is_none_or(|call| {
                // A property or a longer JS identifier is not the global process object.
                let prefix = &script[..call.start()];
                prefix.ends_with(['$', '#']) || prefix.trim_end().ends_with('.')
            })
    });
    if writes || SCRIPT_OPEN_WRITE_RE.is_match(script) {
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
