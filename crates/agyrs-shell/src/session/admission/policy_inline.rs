//! Inline script policy inspection, `ANTIGRAVITY_*` token guards, and POSIX positional expansion.

use super::policy::{SegToken, check_interactive_input, check_subprocess_argv};
use super::policy_targets::{ProtectedRoot, check_protected_target};
use crate::{env::bash_single_quote, exec::Runtime};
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

macro_rules! pattern {
    ($($part:literal),+ $(,)?) => {
        LazyLock::new(|| Regex::new(concat!($($part),+)).expect("valid static policy regex"))
    };
}

static SCRIPT_EXEC_RE: LazyLock<Regex> = pattern!(
    r"\bos\s*\.\s*(?:system|popen|exec[lv]p?e?|spawn[lv]p?e?|startfile)\b",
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
);

static RUBY_EXEC_RE: LazyLock<Regex> = pattern!(r"%x[\(\[\{<\|/!]");

static SCRIPT_DESTRUCTIVE_RE: LazyLock<Regex> = pattern!(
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
);

static SCRIPT_WRITE_OP_RE: LazyLock<Regex> = pattern!(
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
);

static SCRIPT_OPEN_WRITE_RE: LazyLock<Regex> = pattern!(
    r#"\bopen\s*\([^);\n]*(?:,\s*(?:mode\s*=\s*)?['"][rbtU]*[wax+][rbtU+]*['"]|['"]\s*(?:>>?|\+<|\+>))"#,
);

static HOST_ENV_REF_RE: LazyLock<Regex> = pattern!(
    r"(?i)(?:\$(?:\{[!#]?)?|\benv:[/\\]*",
    r#"|\b(?:env|environ|_env)\s*(?:\.\s*|[\[{]\s*['"]?)"#,
    r"|\b(?:getenv|getenvironmentvariable|(?:env|environ)\s*\.\s*(?:get|fetch|pop|setdefault))",
    r#"\s*\(\s*['"]?)antigravity_[a-z0-9_]"#,
    r"|%antigravity_[a-z0-9_]+(?:%|:)|!antigravity_[a-z0-9_]+(?:!|:)",
);

pub(super) fn check_antigravity_env_ref(text: &str) -> Result<(), String> {
    if HOST_ENV_REF_RE.is_match(text) {
        return Err("ANTIGRAVITY_* host token access".into());
    }
    Ok(())
}

pub(super) fn contains_shell_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let is_word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let boundary = |i: usize| !bytes.get(i).is_some_and(is_word);
    !word.is_empty()
        && bytes.windows(word.len()).enumerate().any(|(i, part)| {
            part.eq_ignore_ascii_case(word.as_bytes())
                && boundary(i.wrapping_sub(1))
                && boundary(i + word.len())
        })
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
        "ruby" => extract_short_flag_inline(args, ScriptLang::Ruby, "e", "-I -r -C -E -F -K -W"),
        "perl" => extract_short_flag_inline(args, ScriptLang::Perl, "eE", "-I -M -m -f -C -x"),
        "php" => {
            extract_short_flag_inline(args, ScriptLang::Php, "rRBE", "-c -d -z --define --ini")
        }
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

const NODE_VALUES: &str = "-r --require --import --loader --experimental-loader --input-type \
    --max-old-space-size --env-file --env-file-if-exists -C --conditions --title --config --cwd --preload";

pub(super) fn node_invocation(args: &[SegToken]) -> NodeInvocation<'_> {
    let mut parsed = NodeInvocation::default();
    let mut words = args.iter().map(|t| t.text.as_str());
    while let Some(raw) = words.next() {
        let cluster = raw.strip_prefix('-').unwrap_or("");
        if raw == "--" {
            parsed.script = words.next();
            break;
        } else if raw == "--interactive" {
            parsed.interactive = true;
        } else if matches!(raw, "--eval" | "--print") {
            parsed.scripts.extend(words.next().map(str::to_owned));
        } else if let Some(code) = raw
            .strip_prefix("--eval=")
            .or_else(|| raw.strip_prefix("--print="))
        {
            parsed.scripts.push(code.to_owned());
        } else if NODE_VALUES.split_ascii_whitespace().any(|flag| flag == raw) {
            words.next();
        } else if !cluster.is_empty() && cluster.bytes().all(|b| matches!(b, b'i' | b'e' | b'p')) {
            parsed.interactive |= cluster.contains('i');
            if cluster.contains(['e', 'p']) {
                parsed.scripts.extend(words.next().map(str::to_owned));
            }
        } else if !raw.starts_with('-') {
            parsed.script = Some(raw);
            break;
        }
    }
    parsed
}

fn extract_deno_inline(args: &[SegToken]) -> Option<(ScriptLang, Vec<String>)> {
    let mut scripts = Vec::new();
    let mut words = args.iter().map(|t| t.text.as_str());
    let mut eval = false;
    while let Some(raw) = words.next() {
        match raw {
            "--" => {
                if eval {
                    scripts.extend(words.next().map(str::to_owned));
                }
                break;
            }
            "--ext" | "--config" | "-c" | "--import-map" | "--lock" | "--v8-flags" if eval => {
                words.next();
            }
            "eval" if !eval => eval = true,
            "-e" | "--eval" if !eval => scripts.extend(words.next().map(str::to_owned)),
            _ if !eval && raw.starts_with("--eval=") => scripts.push(raw[7..].to_owned()),
            _ if raw.starts_with('-') => {}
            _ => {
                if eval {
                    scripts.push(raw.to_owned());
                }
                break;
            }
        }
    }
    (!scripts.is_empty()).then_some((ScriptLang::Js, scripts))
}

fn extract_short_flag_inline(
    args: &[SegToken],
    lang: ScriptLang,
    flags: &str,
    values: &str,
) -> Option<(ScriptLang, Vec<String>)> {
    let mut scripts = Vec::new();
    let mut words = args.iter().map(|t| t.text.as_str());
    while let Some(raw) = words.next() {
        if raw == "--" || !raw.starts_with('-') {
            break;
        }
        if raw.chars().nth(1).is_some_and(|flag| flags.contains(flag)) {
            let code = raw.get(2..).filter(|s| !s.is_empty());
            scripts.extend(code.or_else(|| words.next()).map(str::to_owned));
        } else if values.split_ascii_whitespace().any(|flag| flag == raw) {
            words.next();
        } else if lang == ScriptLang::Perl
            && !raw[1..].starts_with(['I', 'M', 'm', 'f', 'C', 'x'])
            && raw.ends_with(['e', 'E'])
            && raw[1..].bytes().all(|b| b.is_ascii_alphabetic())
        {
            scripts.extend(words.next().map(str::to_owned));
        }
    }
    (!scripts.is_empty()).then_some((lang, scripts))
}

fn extract_script_literals(script: &str) -> Vec<String> {
    let mut chars = script.chars();
    let mut out = Vec::new();
    while let Some(quote) = chars.find(|ch| matches!(ch, '"' | '\'' | '`')) {
        let pair = if quote == '\'' { "''" } else { "\"\"" };
        let triple = quote != '`' && chars.as_str().starts_with(pair);
        if triple {
            chars = chars.as_str()[2..].chars();
        }
        let mut buf = String::new();
        while let Some(ch) = chars.next() {
            if ch == quote && (!triple || chars.as_str().starts_with(pair)) {
                if triple {
                    chars = chars.as_str()[2..].chars();
                }
                break;
            }
            if ch == '\\' && chars.as_str().starts_with(['\\', quote]) {
                buf.extend(chars.next());
            } else {
                buf.push(ch);
            }
        }
        if !buf.is_empty() {
            out.push(buf);
        }
    }
    out
}

fn is_sensitive_script_write_literal(lit: &str) -> bool {
    let norm = lit.trim().replace('\\', "/").to_ascii_lowercase();
    static SENSITIVE: LazyLock<Regex> = pattern!(
        r"(?:^|/)\.(?:ssh|git|gitconfig)(?:/|$)|\.gemini/config",
        r"|^(?:c:/windows(?:/|$)|c:/(?:program files|programdata)/|%systemroot%|%windir%",
        r"|/etc(?:/|$)|/(?:usr/bin|bin|sbin)/)"
    );
    SENSITIVE.is_match(&norm)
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
    static LITERAL: LazyLock<Regex> =
        pattern!(r#"(?s)\A(?:'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*")\z"#);
    (value.starts_with('\'') || matches!(lang, ScriptLang::Python | ScriptLang::Js))
        && LITERAL.is_match(value)
}

static SINGLE_PYTHON_REMOVE: LazyLock<Regex> = pattern!(
    r"\A\s*(?:import[ \t]+os\s*(?:;|\n)\s*)?os\s*\.\s*remove\s*\(\s*([rR]?)",
    r#"(?:'([^'\r\n]+)'|"([^"\r\n]+)")\s*\)\s*;?\s*\z"#,
);

fn check_single_remove(
    script: &str,
    cwd: &Path,
    protected: &[ProtectedRoot],
) -> Result<(), String> {
    let denied = || "inline script destructive operation".to_owned();
    let captures = SINGLE_PYTHON_REMOVE.captures(script).ok_or_else(denied)?;
    let value = captures.get(2).or(captures.get(3)).ok_or_else(denied)?;
    let value = value.as_str();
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

pub(super) const SUBPROCESS_DENIED: &str = "inline script subprocess execution";
pub(super) static SUBPROCESS: LazyLock<Regex> = pattern!(r"\bsubprocess\b");

static PYTHON_DYNAMIC_RE: LazyLock<Regex> =
    pattern!(r"\b(?:__import__|importlib)\b|\b(?:getattr|eval|exec|compile)\s*\(");

// Parse a closed subset of simple statements. Matching call-shaped substrings would
// also accept comments, rebinding, extra positional Popen parameters and expressions.
static PYTHON_TOKEN: LazyLock<Regex> = pattern!(
    r#"[rR]?(?:'(?:[^'\\\r\n]|\\[^\r\n])*'|"(?:[^"\\\r\n]|\\[^\r\n])*")"#,
    r"|[a-zA-Z_][a-zA-Z_0-9]*|[0-9]+|[\[\]().,=;\n]|[ \t\r]+|.",
);

fn python_literal(token: &str) -> Option<String> {
    let raw = token.starts_with(['r', 'R']);
    let quoted = &token[usize::from(raw)..];
    let quote = quoted.chars().next().filter(|q| matches!(q, '\'' | '"'))?;
    let value = quoted[1..].strip_suffix(quote)?;
    if raw {
        return Some(value.to_owned());
    }
    let mut chars = value.chars().peekable();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let kind = chars.next()?;
        let mut hex = |len| {
            char::from_u32((0..len).try_fold(0, |n, _| Some(n * 16 + chars.next()?.to_digit(16)?))?)
        };
        out.push(match kind {
            'x' => hex(2)?,
            'u' => hex(4)?,
            'U' => hex(8)?,
            first @ '0'..='7' => {
                let mut code = first.to_digit(8)?;
                for _ in 0..2 {
                    if let Some(digit) = chars.next_if(|c| matches!(c, '0'..='7')) {
                        code = code * 8 + digit.to_digit(8)?;
                    }
                }
                char::from_u32(code)?
            }
            c @ ('\\' | '\'' | '"') => c,
            'a' => '\x07',
            'b' => '\x08',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\x0b',
            _ => return None,
        });
    }
    Some(out)
}

fn python_name(s: &str) -> bool {
    const RESERVED: &str = "False None True and as assert async await break class continue def del elif else \
        except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield";
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !RESERVED.split_ascii_whitespace().any(|word| word == s)
}

fn binding(name: &str) -> bool {
    python_name(name) && !matches!(name, "sys" | "subprocess" | "print")
}

fn data_literal(token: &str) -> bool {
    python_literal(token).is_some_and(|s| {
        !s.contains('\0') && !SUBPROCESS.is_match(&s) && check_antigravity_env_ref(&s).is_ok()
    })
}

fn python_print(args: &[&str]) -> bool {
    let mut seen = std::collections::HashSet::new();
    args.strip_suffix(&[","])
        .unwrap_or(args)
        .split(|s| *s == ",")
        .all(|arg| match arg {
            [key @ ("sep" | "end"), "=", value] => seen.insert(key) && data_literal(value),
            [v] => seen.is_empty() && (binding(v) || data_literal(v)),
            [v, ".", attr] => seen.is_empty() && binding(v) && binding(attr),
            _ => false,
        })
}

fn python_call(args: &[&str], sys: bool) -> Option<(Vec<SegToken>, Option<String>)> {
    let mut it = args.iter().copied().peekable();
    let mut tokens = Vec::new();
    let mut cwd = None;
    let mut seen = std::collections::HashSet::new();
    while let Some(first) = it.next() {
        let (key, value) = if seen.is_empty() && matches!(first, "[" | "(") {
            ("args", first)
        } else {
            it.next_if_eq(&"=")?;
            (first, it.next()?)
        };
        if !seen.insert(key) {
            return None;
        }
        match key {
            "args" if matches!(value, "[" | "(") => {
                let end = if value == "[" { "]" } else { ")" };
                loop {
                    let item = it.next()?;
                    let text = if sys && tokens.is_empty() && item == "sys" {
                        (it.next()? == "." && it.next()? == "executable")
                            .then(|| "python".to_owned())?
                    } else {
                        python_literal(item)?
                    };
                    if text.contains('\0') {
                        return None;
                    }
                    tokens.push(SegToken {
                        text,
                        quoted: true,
                        comma_after: false,
                    });
                    match it.next()? {
                        "," if it.next_if_eq(&end).is_some() => break,
                        "," => continue,
                        "]" if end == "]" => break,
                        ")" if end == ")" && tokens.len() > 1 => break,
                        _ => return None,
                    }
                }
            }
            "cwd" => cwd = Some(python_literal(value)?),
            "shell" if value == "False" => {}
            "capture_output" | "text" | "check" | "universal_newlines" | "close_fds"
                if matches!(value, "True" | "False") => {}
            "timeout" | "bufsize" if value.parse::<u32>().is_ok() => {}
            "input" | "encoding" | "errors" if data_literal(value) => {}
            _ => return None,
        }
        if it.next().is_some_and(|s| s != ",") {
            return None;
        }
    }
    let exe = &tokens.first()?.text;
    if exe.trim().is_empty()
        || exe.trim() != exe
        || exe.ends_with(['.', '/', '\\'])
        || exe.contains('"')
    {
        return None;
    }
    if seen.contains("input") {
        // Reuse the stdin gate without exposing the input or splitting literal arguments.
        let quoted: Vec<_> = tokens.iter().map(|t| bash_single_quote(&t.text)).collect();
        check_interactive_input(&quoted.join(" "), Runtime::Bash).ok()?;
    }
    Some((tokens, cwd))
}

fn check_python_subprocess(
    script: &str,
    cwd: &Path,
    protected: &[ProtectedRoot],
    depth: usize,
) -> Result<(), String> {
    if script.contains(['$', '`', '\0']) {
        return Err(SUBPROCESS_DENIED.into());
    }
    // Only a top-level newline separates statements. The argument parser
    // checks the exact delimiter pairs and consumes every token.
    let mut nesting = 0usize;
    let mut words = Vec::new();
    for t in PYTHON_TOKEN.find_iter(script).map(|m| m.as_str()) {
        let t = if nesting == 0 && t == "\n" { ";" } else { t };
        match t {
            "(" | "[" => nesting += 1,
            ")" | "]" => nesting = nesting.checked_sub(1).ok_or(SUBPROCESS_DENIED)?,
            t if t.trim().is_empty() => continue,
            ";" if nesting > 0 => return Err(SUBPROCESS_DENIED.into()),
            _ => {}
        }
        words.push(t);
    }
    let (mut imported, mut sys, mut called) = (false, false, false);
    for stmt in words.split(|t| *t == ";").filter(|s| !s.is_empty()) {
        if let ["import", names @ ..] = stmt {
            for item in names.split(|s| *s == ",") {
                match item {
                    ["subprocess"] => imported = true,
                    ["sys"] => sys = true,
                    [n] if python_name(n) => {}
                    _ => return Err(SUBPROCESS_DENIED.into()),
                }
            }
            continue;
        }
        let args = match stmt {
            ["print", "(", args @ .., ")"] if python_print(args) => continue,
            [v, "=", rest @ ..] if binding(v) => rest,
            _ => stmt,
        };
        let ["subprocess", ".", func, "(", args @ .., ")"] = args else {
            return Err(SUBPROCESS_DENIED.into());
        };
        const METHODS: [&str; 5] = ["run", "check_output", "check_call", "call", "Popen"];
        if !imported || !METHODS.contains(func) {
            return Err(SUBPROCESS_DENIED.into());
        }
        let (tokens, dir) = python_call(args, sys).ok_or(SUBPROCESS_DENIED)?;
        let effective = if let Some(path) = dir {
            if path.trim() != path
                || path.starts_with(['~', '/', '\\', '%'])
                || SUBPROCESS.is_match(&path)
                || is_sensitive_script_write_literal(&path)
            {
                return Err(SUBPROCESS_DENIED.into());
            }
            check_protected_target(&path, cwd, protected, "subprocess cwd")?;
            resolve_checked_path(&path, cwd).map_err(|_| SUBPROCESS_DENIED)?
        } else {
            cwd.to_owned()
        };
        check_subprocess_argv(&tokens, &effective, protected, depth)?;
        called = true;
    }
    if !called || nesting != 0 {
        return Err(SUBPROCESS_DENIED.into());
    }
    Ok(())
}

pub(super) fn check_inline_script(
    script: &str,
    lang: ScriptLang,
    cwd: &Path,
    protected: &[ProtectedRoot],
    depth: usize,
    direct_interpreter: bool,
) -> Result<(), String> {
    check_antigravity_env_ref(script)?;
    if prints_literal(script, lang) {
        return Ok(());
    }
    if SCRIPT_EXEC_RE.is_match(script)
        || (lang == ScriptLang::Python && PYTHON_DYNAMIC_RE.is_match(script))
        || (lang == ScriptLang::Ruby && RUBY_EXEC_RE.is_match(script))
        || (matches!(lang, ScriptLang::Ruby | ScriptLang::Perl | ScriptLang::Php)
            && script.contains('`'))
    {
        return Err(SUBPROCESS_DENIED.into());
    }
    if SUBPROCESS.is_match(script) {
        if lang != ScriptLang::Python || !direct_interpreter {
            return Err(SUBPROCESS_DENIED.into());
        }
        check_python_subprocess(script, cwd, protected, depth)?;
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
