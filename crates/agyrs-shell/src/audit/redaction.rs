//! Credential redaction for audit records and diagnostic command lines.
//!
//! Uses strictly linear-time regular expressions (no lookaround or backreferences)
//! combined with `crate::shared::credentials::is_credential_name`.

use crate::shared::credentials::is_credential_name;
use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use regex::Regex;
use std::borrow::Cow;
use std::sync::LazyLock;

const MASK: &str = "[REDACTED]";
const PYTHON_OMITTED: &str = "[python source omitted]";

static PEM_BEGIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN ((?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?)-----")
        .expect("valid PEM begin regex")
});

static TOKEN_LITERAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(^|[^A-Za-z0-9_])(gh[pousr]_[A-Za-z0-9_]{16,}|github_pat_[A-Za-z0-9_]{16,}|sk-(?:proj-|ant-)?[A-Za-z0-9_-]{16,}|(?:sk_live_|rk_live_|pypi-|sbp_|dckr_pat_|xapp-|whsec_|tskey-)[A-Za-z0-9_-]{16,}|glpat-[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{20,}|hf_[A-Za-z0-9]{20,}|(?:AKIA|ASIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{20,}|ya29\.[A-Za-z0-9._-]{16,}|xox[baprs]-[A-Za-z0-9-]{12,})\b",
    )
    .expect("valid token literal regex")
});

static JWT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{5,}\.eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{8,}\b")
        .expect("valid JWT regex")
});

static BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|[^\w=-])(Bearer[ \t]+)[A-Za-z0-9._~+/=-]+").expect("valid Bearer regex")
});

static BASIC_AUTH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[^\w=-])(Basic[ \t]+)(?:[A-Za-z0-9+/]{8,}={0,2}|[A-Za-z0-9._~+/-]+:[A-Za-z0-9._~+/-]+)",
    )
    .expect("valid Basic auth regex")
});

static AMBIGUOUS_OP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:sshpass|cmdkey|securestring|convertto-securestring|setenvironmentvariable|networkcredential)\b|\b(?:docker|podman|gh|npm|yarn|pnpm|az|aws|gcloud|helm|oras|jfrog|vault|oc|cf|heroku|fly(?:ctl)?|nuget|cargo|poetry|twine|pip|conan|skopeo|crane|regctl|buildah|bw|op)\b(?:[ \t]+(?:--?[a-z0-9-]+(?:=[^\s]+)?|auth)){0,8}[ \t]+login\b|\blogin[ \t]+(?:-[^\s]*p|--(?:password(?:-stdin)?|with-token|token)(?:[=:\s]|$))|\b(?:net1?(?:\.exe)?\s+(?:user|use)\s+\S+\s+\S+|configure\s+set|put-parameter|(?:create|update)-secret|put-secret-value|secret\s+set|keyvault\s+secret)\b|\breg(?:\.exe)?\s+add\b[^\r\n]*(?:pass|secret|token|key|cred|auth|pwd)|\bconfig\s+set\b[^\r\n]*(?:_auth|pass|token|secret|key|cred)|http\.(?:extraheader|proxy)|_auth(?:token)?\b",
    )
    .expect("valid ambiguous op regex")
});

static SECRET_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:(?:proxy-)?authorization|(?:set-)?cookie|x-api-key|x-(?:auth|vault|access|session|security)-token|x-amz-security-token|private-token)[ \t]*:",
    )
    .expect("valid secret header regex")
});

static CLI_OPERANDS: LazyLock<Vec<(Regex, Regex)>> = LazyLock::new(|| {
    vec![
        (
            Regex::new(r"(?i)\bcurl\b").expect("curl regex"),
            Regex::new(
                r"(?:^|\s)-(?:[^-\s]*[bEuxU]|(?i:-(?:cert|cookie|oauth2?-bearer|(?:proxy-|tls|proxy-tls)?pass(?:word)?|(?:pre)?proxy|socks(?:4a?|5(?:-hostname)?)?|user|proxy-user)(?:[=:\s]|$)))",
            )
            .expect("curl operand regex"),
        ),
        (
            Regex::new(r"(?i)\b(?:mysql|mariadb|mongosh?|psql)\b").expect("db cli regex"),
            Regex::new(r"(?i)(?:^|\s)-(?:[^\s-]*[pu]|-(?:dbname|password|user)(?:[=:\s]|$))")
                .expect("db operand regex"),
        ),
        (
            Regex::new(r"(?i)\bredis-cli\b").expect("redis-cli regex"),
            Regex::new(r"(?i)\bAUTH\b|(?:^|\s)-(?:[^-\s]*[au]|-(?:pass|user)(?:[=:\s]|$))")
                .expect("redis operand regex"),
        ),
        (
            Regex::new(r"(?i)\b(?:openssl|wget)\b").expect("openssl/wget regex"),
            Regex::new(r"(?i)(?:^|\s)--?(?:pass(?:in|out)?|(?:http-|proxy-|ftp-)?password|user)(?:[=:\s]|$)")
                .expect("openssl/wget operand regex"),
        ),
    ]
});

static LEADING_PROGRAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(curl|wget|mysql|mariadb|psql|redis-cli|mongosh?|sshpass|openssl|setx|cmdkey|runas|net1?|reg|az|aws|gh|docker|podman|npm)\b",
    )
    .expect("valid leading program regex")
});

static URL_CREDENTIAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b([a-z][\w+.-]*://)[^ \t\r\n'"/?#]+@"#).expect("valid URL credential regex")
});

static ENV_ASSIGN_OUTPUT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(^|[^A-Za-z0-9_$-])(\$env:)?([A-Za-z_][A-Za-z0-9_-]*)([ \t]*=[ \t]*)("[^"\r\n]*"|'[^'\r\n]*'|[^\s\r\n;|&'"]+)"#,
    )
    .expect("valid env assignment output regex")
});

/// Complete ASCII-case-insensitive literal superset for Stage 1 (PEM, tokens, JWT, Bearer, Basic).
static STAGE1_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .build([
            "-----begin ",
            "ghp_",
            "gho_",
            "ghu_",
            "ghs_",
            "ghr_",
            "github_pat_",
            "sk-",
            "sk_live_",
            "rk_live_",
            "pypi-",
            "sbp_",
            "dckr_pat_",
            "xapp-",
            "whsec_",
            "tskey-",
            "glpat-",
            "npm_",
            "hf_",
            "akia",
            "asia",
            "aiza",
            "ya29.",
            "xoxb-",
            "xoxa-",
            "xoxp-",
            "xoxr-",
            "xoxs-",
            "eyj",
            "bearer",
            "basic",
        ])
        .expect("valid stage 1 Aho-Corasick prefilter")
});

/// Complete ASCII-case-insensitive literal superset for Stage 2 (ambiguous ops, secret headers, CLI operands).
static STAGE2_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .build([
            "sshpass",
            "cmdkey",
            "securestring",
            "setenvironmentvariable",
            "networkcredential",
            "login",
            "net",
            "configure",
            "put-parameter",
            "-secret",
            "put-secret-value",
            "secret",
            "reg",
            "config",
            "http.",
            "_auth",
            "authorization",
            "cookie",
            "x-api-key",
            "-token",
            "private-token",
            "curl",
            "mysql",
            "mariadb",
            "mongo",
            "psql",
            "redis-cli",
            "openssl",
            "wget",
        ])
        .expect("valid stage 2 Aho-Corasick prefilter")
});

/// Complete ASCII-case-insensitive literal trigger set for Stage 3 (`=`, `--`, `set` / `setx`).
static STAGE3_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .build(["=", "--", "set"])
        .expect("valid stage 3 Aho-Corasick prefilter")
});

const REDACTED_VALUE_OPTIONS: &[&str] = &[
    "--api-key",
    "--password",
    "--passwd",
    "--pass",
    "--pwd",
    "--client-secret",
    "--access-token",
    "--auth-token",
    "--token",
    "--auth",
];

fn redact_pem_private_keys(input: &str) -> String {
    if !input.contains("-----BEGIN ") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(caps) = PEM_BEGIN_RE.captures(&input[cursor..]) {
        let full = caps.get(0).expect("group 0 always exists");
        let kind = caps.get(1).expect("group 1 always exists").as_str();
        let match_start = cursor + full.start();
        let after_begin = cursor + full.end();
        out.push_str(&input[cursor..match_start]);
        out.push_str(MASK);

        let end_marker = format!("-----END {kind}-----");
        if let Some(rel_end) = input[after_begin..].find(&end_marker) {
            cursor = after_begin + rel_end + end_marker.len();
        } else {
            cursor = input.len();
            break;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn is_redacted_option_name(word: &str) -> bool {
    REDACTED_VALUE_OPTIONS
        .iter()
        .any(|opt| word.eq_ignore_ascii_case(opt))
}

fn split_sensitive_option_inline(word: &str) -> Option<(&str, char, bool)> {
    let bytes = word.as_bytes();
    for opt in REDACTED_VALUE_OPTIONS {
        let n = opt.len();
        if bytes
            .get(..n)
            .is_some_and(|head| head.eq_ignore_ascii_case(opt.as_bytes()))
            && let Some(&sep @ (b'=' | b':')) = bytes.get(n)
        {
            return Some((&word[..n], sep as char, bytes.len() > n + 1));
        }
    }
    None
}

fn is_valid_env_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteMode {
    Double,
    Single,
    AnsiCSingle,
}

fn is_shell_separator(seg: &str) -> bool {
    matches!(seg, "&" | "&&" | "|" | "||" | ";")
}

fn is_double_quote_escape(cur: u8, next: Option<u8>, allow_backtick_escape: bool) -> bool {
    (cur == b'\\' && matches!(next, Some(b'"' | b'\\')))
        || (allow_backtick_escape && cur == b'`' && matches!(next, Some(b'"' | b'`')))
}

/// Split `body` into alternating `(slice, is_ws)` chunks while keeping quoted substrings
/// (`'...'`, `$'...'`, and `"..."`) glued inside a single non-whitespace token and splitting
/// unquoted shell command separators (`;`, `&`, `&&`, `|`, `||`) into standalone tokens.
fn split_quote_aware_tokens(body: &str, allow_backtick_escape: bool) -> Vec<(&str, bool)> {
    let mut segments = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            let start = i;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            segments.push((&body[start..i], true));
            continue;
        }
        if bytes[i] == b';' {
            segments.push((&body[i..i + 1], false));
            i += 1;
            continue;
        }
        if matches!(bytes[i], b'&' | b'|') {
            let len = if bytes.get(i + 1) == Some(&bytes[i]) {
                2
            } else {
                1
            };
            segments.push((&body[i..i + len], false));
            i += len;
            continue;
        }
        let start = i;
        let mut quote: Option<QuoteMode> = None;
        while i < bytes.len() {
            let b = bytes[i];
            match quote {
                Some(QuoteMode::Double) => {
                    if is_double_quote_escape(b, bytes.get(i + 1).copied(), allow_backtick_escape) {
                        i += 2;
                    } else {
                        if b == b'"' {
                            quote = None;
                        }
                        i += 1;
                    }
                }
                Some(QuoteMode::AnsiCSingle) => {
                    if b == b'\\' && matches!(bytes.get(i + 1), Some(b'\'' | b'\\')) {
                        i += 2;
                    } else {
                        if b == b'\'' {
                            quote = None;
                        }
                        i += 1;
                    }
                }
                Some(QuoteMode::Single) => {
                    if b == b'\'' {
                        quote = None;
                    }
                    i += 1;
                }
                None => {
                    if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|') {
                        break;
                    }
                    if b == b'\\' && matches!(bytes.get(i + 1), Some(b'"' | b'\'' | b'\\' | b'$')) {
                        i += 2;
                    } else if b == b'$' && bytes.get(i + 1) == Some(&b'\'') {
                        quote = Some(QuoteMode::AnsiCSingle);
                        i += 2;
                    } else if b == b'"' {
                        quote = Some(QuoteMode::Double);
                        i += 1;
                    } else if b == b'\'' {
                        quote = Some(QuoteMode::Single);
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
            }
        }
        segments.push((&body[start..i], false));
    }
    segments
}

/// If `seg` is wholly enclosed in a single outer pair of quotes (`"..."`, `'...'`, or `$'...'`),
/// return `(open_quote, inner, close_quote)`.
fn strip_outer_quotes(seg: &str, allow_backtick_escape: bool) -> Option<(&str, &str, &str)> {
    let bytes = seg.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
        let end = bytes.len() - 1;
        let mut i = 1;
        while i < end {
            let next = (i + 1 < end).then(|| bytes[i + 1]);
            if is_double_quote_escape(bytes[i], next, allow_backtick_escape) {
                i += 2;
            } else if bytes[i] == b'"' {
                return None;
            } else {
                i += 1;
            }
        }
        return Some(("\"", &seg[1..end], "\""));
    }
    if bytes.len() >= 2 && bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'' {
        let end = bytes.len() - 1;
        let mut i = 1;
        while i < end {
            if bytes[i] == b'\'' {
                if i + 1 < end && bytes[i + 1] == b'\'' {
                    i += 2;
                } else {
                    return None;
                }
            } else {
                i += 1;
            }
        }
        return Some(("'", &seg[1..end], "'"));
    }
    if bytes.len() >= 3 && bytes[0] == b'$' && bytes[1] == b'\'' && bytes[bytes.len() - 1] == b'\''
    {
        let end = bytes.len() - 1;
        let mut i = 2;
        while i < end {
            if bytes[i] == b'\\' && i + 1 < end && matches!(bytes[i + 1], b'\'' | b'\\') {
                i += 2;
            } else if bytes[i] == b'\'' {
                return None;
            } else {
                i += 1;
            }
        }
        return Some(("$'", &seg[2..end], "'"));
    }
    None
}

fn extract_assignment_var_name(lhs: &str) -> Option<&str> {
    let trimmed = if lhs
        .as_bytes()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"$env:"))
    {
        &lhs[5..]
    } else {
        lhs
    };
    is_valid_env_ident(trimmed).then_some(trimmed)
}

fn mask_assignment_rhs(out: &mut String, lhs: &str, rhs: &str, in_cmd_set: bool) -> (bool, bool) {
    out.push_str(lhs);
    out.push('=');
    if !rhs.is_empty() {
        out.push_str(MASK);
    }
    (rhs.is_empty() && !in_cmd_set, in_cmd_set)
}

fn mask_tokens_and_assignments(body: &str, allow_backtick_escape: bool) -> String {
    let segments = split_quote_aware_tokens(body, allow_backtick_escape);
    let mut out = String::with_capacity(body.len() + 16);
    let mut mask_next_word = false;
    let mut mask_rest_of_line = false;
    let mut pending_assign_lhs = false;
    let mut after_setx = false;
    let mut in_cmd_set = false;

    for (seg, is_ws) in segments {
        if is_ws {
            if seg.contains('\n') || seg.contains('\r') {
                mask_rest_of_line = false;
                pending_assign_lhs = false;
                after_setx = false;
                in_cmd_set = false;
            }
            out.push_str(seg);
            continue;
        }
        if mask_rest_of_line {
            if is_shell_separator(seg) {
                mask_rest_of_line = false;
                in_cmd_set = false;
                out.push_str(seg);
            } else {
                out.push_str(MASK);
            }
            continue;
        }
        if mask_next_word {
            mask_next_word = false;
            if is_shell_separator(seg) {
                in_cmd_set = false;
                out.push_str(seg);
            } else {
                out.push_str(MASK);
            }
            continue;
        }
        if pending_assign_lhs {
            pending_assign_lhs = false;
            if let Some(after_eq) = seg.strip_prefix('=') {
                (mask_next_word, mask_rest_of_line) =
                    mask_assignment_rhs(&mut out, "", after_eq, in_cmd_set);
                continue;
            }
        }
        if after_setx {
            after_setx = false;
            out.push_str(seg);
            let candidate =
                strip_outer_quotes(seg, allow_backtick_escape).map_or(seg, |(_, inner, _)| inner);
            if is_credential_name(candidate) {
                mask_next_word = true;
            }
            continue;
        }
        if is_shell_separator(seg) {
            in_cmd_set = false;
            out.push_str(seg);
            continue;
        }
        if seg.eq_ignore_ascii_case("setx") || seg.eq_ignore_ascii_case("setx.exe") {
            out.push_str(seg);
            after_setx = true;
            continue;
        }
        if seg.eq_ignore_ascii_case("set") {
            out.push_str(seg);
            in_cmd_set = true;
            continue;
        }
        if is_redacted_option_name(seg) {
            out.push_str(seg);
            mask_next_word = true;
            continue;
        }
        if let Some((prefix, sep, has_inline_value)) = split_sensitive_option_inline(seg) {
            out.push_str(prefix);
            out.push(sep);
            if has_inline_value {
                out.push_str(MASK);
            } else {
                mask_next_word = true;
            }
            continue;
        }
        if let Some((open_q, inner, close_q)) = strip_outer_quotes(seg, allow_backtick_escape)
            && let Some(eq_idx) = inner.find('=')
        {
            let lhs = &inner[..eq_idx];
            let rhs = &inner[eq_idx + 1..];
            if let Some(var_name) = extract_assignment_var_name(lhs)
                && is_credential_name(var_name)
            {
                out.push_str(open_q);
                out.push_str(lhs);
                out.push('=');
                if !rhs.is_empty() {
                    out.push_str(MASK);
                }
                out.push_str(close_q);
                continue;
            }
        }
        if let Some(eq_idx) = seg.find('=') {
            let lhs = &seg[..eq_idx];
            let rhs = &seg[eq_idx + 1..];
            if let Some(var_name) = extract_assignment_var_name(lhs)
                && is_credential_name(var_name)
            {
                (mask_next_word, mask_rest_of_line) =
                    mask_assignment_rhs(&mut out, lhs, rhs, in_cmd_set);
                continue;
            }
        } else if let Some(var_name) = extract_assignment_var_name(seg)
            && is_credential_name(var_name)
        {
            pending_assign_lhs = true;
        }
        out.push_str(seg);
    }

    out
}

fn redact_stage1(text: &str) -> Cow<'_, str> {
    if !STAGE1_AC.is_match(text) {
        return Cow::Borrowed(text);
    }
    let s1 = redact_pem_private_keys(text);
    let s2 = TOKEN_LITERAL_RE.replace_all(&s1, "$1[REDACTED]");
    let s3 = JWT_RE.replace_all(&s2, MASK);
    let s4 = BEARER_RE.replace_all(&s3, "$1$2[REDACTED]");
    Cow::Owned(
        BASIC_AUTH_RE
            .replace_all(&s4, "$1$2[REDACTED]")
            .into_owned(),
    )
}

fn redact_shell_source(command: &str, allow_backtick_escape: bool) -> String {
    if command.is_empty() {
        return String::new();
    }

    // Stage 1: Replace literal private keys, known token prefixes, JWTs and Bearer/Basic tokens.
    let text = redact_stage1(command);

    // Stage 2: High-risk login / auth header / credential CLI invocations.
    let is_ambiguous = STAGE2_AC.is_match(text.as_ref())
        && (AMBIGUOUS_OP_RE.is_match(&text)
            || SECRET_HEADER_RE.is_match(&text)
            || CLI_OPERANDS
                .iter()
                .any(|(prog, operand)| prog.is_match(&text) && operand.is_match(&text)));
    if is_ambiguous {
        if let Some(caps) = LEADING_PROGRAM_RE.captures(&text)
            && let Some(prog) = caps.get(1)
        {
            return format!("{} {MASK}", prog.as_str());
        }
        return MASK.to_string();
    }

    // Stage 3: Quote-aware masking for credential assignments and sensitive CLI flags.
    let masked: Cow<'_, str> = if STAGE3_AC.is_match(text.as_ref()) {
        Cow::Owned(mask_tokens_and_assignments(&text, allow_backtick_escape))
    } else {
        text
    };

    // Stage 4: Mask URL credentials (`scheme://user:pass@host`) in place.
    if masked.contains("://")
        && let Cow::Owned(replaced) = URL_CREDENTIAL_RE.replace_all(&masked, "$1[REDACTED]@")
    {
        return replaced;
    }

    masked.into_owned()
}

/// Redact secrets from an executed command according to its runtime `shell`.
///
/// For `shell == "python"`, returns `"[python source omitted]"` directly.
pub fn redact_command(command: &str, shell: &str) -> String {
    if command.is_empty() {
        return String::new();
    }
    if shell.eq_ignore_ascii_case("python") {
        return PYTHON_OMITTED.to_string();
    }
    redact_shell_source(command, shell.eq_ignore_ascii_case("pwsh"))
}

/// Generic redaction for diagnostic text, process command lines and audit `reason` strings.
pub fn redact_text(text: &str) -> String {
    redact_shell_source(text, false)
}

fn replace_extra_secrets<'a>(text: &'a str, extra_secrets: &[String]) -> Cow<'a, str> {
    let mut secrets: Vec<&str> = extra_secrets
        .iter()
        .map(String::as_str)
        .filter(|s| s.len() >= 8 && *s != MASK)
        .collect();
    if secrets.is_empty() {
        return Cow::Borrowed(text);
    }
    secrets.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
    if let Ok(ac) = AhoCorasickBuilder::new()
        .match_kind(MatchKind::LeftmostLongest)
        .build(&secrets)
    {
        return if ac.is_match(text) {
            Cow::Owned(ac.replace_all(text, &vec![MASK; secrets.len()]))
        } else {
            Cow::Borrowed(text)
        };
    }
    let out = secrets
        .into_iter()
        .fold(text.to_string(), |acc, s| acc.replace(s, MASK));
    Cow::Owned(out)
}

/// Redact tokens, auth headers, URL credentials, credential env assignments, and exact
/// runtime secrets (`len >= 8`) from command stdout/stderr previews returned to the model.
pub fn redact_output_text(text: &str, extra_secrets: &[String]) -> String {
    if text.is_empty() {
        return String::new();
    }
    let extra = replace_extra_secrets(text, extra_secrets);
    let mut cur: Cow<'_, str> = Cow::Owned(redact_stage1(extra.as_ref()).into_owned());
    if cur.contains("://")
        && let Cow::Owned(replaced) = URL_CREDENTIAL_RE.replace_all(cur.as_ref(), "$1[REDACTED]@")
    {
        cur = Cow::Owned(replaced);
    }
    if cur.contains('=')
        && let Cow::Owned(replaced) =
            ENV_ASSIGN_OUTPUT_RE.replace_all(cur.as_ref(), |caps: &regex::Captures<'_>| {
                let var = &caps[3];
                let trimmed = caps[5].trim_matches(|c| c == '"' || c == '\'');
                if !is_credential_name(var) || trimmed.is_empty() || trimmed == MASK {
                    return caps[0].to_string();
                }
                let env_prefix = caps.get(2).map_or("", |m| m.as_str());
                format!("{}{env_prefix}{var}{}{MASK}", &caps[1], &caps[4])
            })
    {
        cur = Cow::Owned(replaced);
    }
    cur.into_owned()
}

#[cfg(test)]
#[path = "redaction_tests.rs"]
mod tests;
