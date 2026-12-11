//! Shared low-level shell quote and escape lexical primitives reused by audit redaction
//! (`audit::redaction`, Tier 2) and command-policy admission (`session::admission::policy`, Tier 5).

/// Active shell quoting context while scanning a command string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuoteMode {
    Single,
    Double,
    AnsiCSingle,
}

/// Shell quoting and escape dialect controlling [`classify_in_quote`] and [`try_open_quote`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuoteDialect {
    /// POSIX / Bash lexical rules (`$'...'`, `\"`/`\\`/`\$`/`` \` ``/newline in `"..."`).
    Bash,
    /// PowerShell lexical rules (`` ` `` escape in `"..."`, `''` escape in `'...'`, no `$'...'`).
    Pwsh,
    /// Audit-redaction Bash rules (keeps `''` intact inside outer-quoted `'...'`).
    RedactionBash,
    /// Conservative audit-redaction PowerShell rules (recognizes both `` `" ``/`` `` `` and
    /// `\"`/`\\` inside `"..."` plus `$'...'` so mixed Windows/Bash strings cannot desync masking).
    RedactionPwsh,
}

impl QuoteDialect {
    pub(crate) const fn allows_ansi_c_single(self) -> bool {
        !matches!(self, Self::Pwsh)
    }

    pub(crate) const fn doubled_single_quote(self) -> bool {
        !matches!(self, Self::Bash)
    }

    pub(crate) const fn is_double_quote_escape(self, cur: char, next: char) -> bool {
        match self {
            Self::Bash => cur == '\\' && matches!(next, '"' | '\\' | '$' | '`' | '\n' | '\r'),
            Self::Pwsh => cur == '`',
            Self::RedactionBash => cur == '\\' && matches!(next, '"' | '\\'),
            Self::RedactionPwsh => {
                (cur == '\\' && matches!(next, '"' | '\\'))
                    || (cur == '`' && matches!(next, '"' | '`'))
            }
        }
    }
}

/// Single-step classification while scanning inside a [`QuoteMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuoteAction {
    /// Closing quote delimiter consumed (1 ASCII char).
    Close,
    /// Literal character consumed (1 char).
    Literal(char),
    /// Two-character escape sequence consumed, emitting the unescaped character.
    Escaped(char),
}

/// Classify the character pair `(cur, next)` while already inside `mode`.
pub(crate) fn classify_in_quote(
    mode: QuoteMode,
    cur: char,
    next: Option<char>,
    dialect: QuoteDialect,
) -> QuoteAction {
    match mode {
        QuoteMode::Single => {
            if cur == '\'' {
                if dialect.doubled_single_quote() && next == Some('\'') {
                    QuoteAction::Escaped('\'')
                } else {
                    QuoteAction::Close
                }
            } else {
                QuoteAction::Literal(cur)
            }
        }
        QuoteMode::AnsiCSingle => {
            if cur == '\\'
                && let Some(escaped) = next
            {
                QuoteAction::Escaped(escaped)
            } else if cur == '\'' {
                QuoteAction::Close
            } else {
                QuoteAction::Literal(cur)
            }
        }
        QuoteMode::Double => {
            if let Some(escaped) = next
                && dialect.is_double_quote_escape(cur, escaped)
            {
                QuoteAction::Escaped(escaped)
            } else if cur == '"' {
                QuoteAction::Close
            } else {
                QuoteAction::Literal(cur)
            }
        }
    }
}

/// Attempt to open a quoted span at `(cur, next)`, returning `(mode, opening_delimiter_len)`.
/// All opening delimiters (`'`, `"`, `$'`) are pure ASCII, so the returned length applies equally
/// to `&[char]` indices and UTF-8 `&str` byte offsets.
pub(crate) const fn try_open_quote(
    cur: char,
    next: Option<char>,
    dialect: QuoteDialect,
) -> Option<(QuoteMode, usize)> {
    if dialect.allows_ansi_c_single() && cur == '$' && matches!(next, Some('\'')) {
        Some((QuoteMode::AnsiCSingle, 2))
    } else if cur == '\'' {
        Some((QuoteMode::Single, 1))
    } else if cur == '"' {
        Some((QuoteMode::Double, 1))
    } else {
        None
    }
}

/// Advance one step inside `*quote` over `chars`, appending any unescaped character into `out`.
/// Returns `false` when `*quote` is `None`.
pub(crate) fn step_quote_chars(
    chars: &[char],
    i: &mut usize,
    quote: &mut Option<QuoteMode>,
    out: &mut String,
    dialect: QuoteDialect,
) -> bool {
    let Some(mode) = *quote else {
        return false;
    };
    let cur = chars[*i];
    let next = chars.get(*i + 1).copied();
    match classify_in_quote(mode, cur, next, dialect) {
        QuoteAction::Close => {
            *quote = None;
            *i += 1;
        }
        QuoteAction::Literal(ch) => {
            out.push(ch);
            *i += 1;
        }
        QuoteAction::Escaped(ch) => {
            out.push(ch);
            *i += 2;
        }
    }
    true
}

/// Advance one step inside `*quote` over UTF-8 slice `s` at valid char boundary `*i`.
/// Returns `false` when `*quote` is `None` or `*i >= s.len()`.
pub(crate) fn step_quote_str(
    s: &str,
    i: &mut usize,
    quote: &mut Option<QuoteMode>,
    dialect: QuoteDialect,
) -> bool {
    let Some(mode) = *quote else {
        return false;
    };
    let mut chars = s[*i..].chars();
    let Some(cur) = chars.next() else {
        return false;
    };
    let next = chars.next();
    match classify_in_quote(mode, cur, next, dialect) {
        QuoteAction::Close => {
            *quote = None;
            *i += cur.len_utf8();
        }
        QuoteAction::Literal(_) => {
            *i += cur.len_utf8();
        }
        QuoteAction::Escaped(escaped) => {
            *i += cur.len_utf8() + escaped.len_utf8();
        }
    }
    true
}

/// If `seg` is wholly enclosed in a single outer pair of quotes (`"..."`, `'...'`, or `$'...'`),
/// return `(open_quote, inner, close_quote)`.
pub(crate) fn strip_outer_quotes(seg: &str, dialect: QuoteDialect) -> Option<(&str, &str, &str)> {
    let mut chars = seg.chars();
    let first = chars.next()?;
    let second = chars.next();
    let (mode, open_len) = try_open_quote(first, second, dialect)?;
    let close_ch = match mode {
        QuoteMode::Double => '"',
        QuoteMode::Single | QuoteMode::AnsiCSingle => '\'',
    };
    if seg.len() < open_len + 1 || !seg.ends_with(close_ch) {
        return None;
    }
    let end = seg.len() - 1;
    let inner = &seg[open_len..end];
    let mut i = 0usize;
    let mut active = Some(mode);
    while i < inner.len() {
        step_quote_str(inner, &mut i, &mut active, dialect);
        active?;
    }
    Some((&seg[..open_len], inner, &seg[end..]))
}

/// Split `body` into alternating `(slice, is_ws)` chunks while keeping quoted substrings
/// (`'...'`, `$'...'`, and `"..."`) glued inside a single non-whitespace token and splitting
/// unquoted shell command separators (`;`, `&`, `&&`, `|`, `||`) into standalone tokens.
pub(crate) fn split_quote_aware_tokens(body: &str, dialect: QuoteDialect) -> Vec<(&str, bool)> {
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
            if step_quote_str(body, &mut i, &mut quote, dialect) {
                continue;
            }
            let b = bytes[i];
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|') {
                break;
            }
            if b == b'\\' && matches!(bytes.get(i + 1), Some(b'"' | b'\'' | b'\\' | b'$')) {
                i += 2;
            } else if let Some((mode, open_len)) = try_open_quote(
                b as char,
                bytes.get(i + 1).copied().map(char::from),
                dialect,
            ) {
                quote = Some(mode);
                i += open_len;
            } else {
                i += 1;
            }
        }
        segments.push((&body[start..i], false));
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialects_handle_bash_pwsh_and_redaction_escapes() {
        assert_eq!(
            classify_in_quote(QuoteMode::Double, '`', Some('"'), QuoteDialect::Bash),
            QuoteAction::Literal('`')
        );
        assert_eq!(
            classify_in_quote(QuoteMode::Double, '`', Some('"'), QuoteDialect::Pwsh),
            QuoteAction::Escaped('"')
        );
        assert_eq!(
            classify_in_quote(QuoteMode::Double, '\\', Some('"'), QuoteDialect::Pwsh),
            QuoteAction::Literal('\\')
        );
        assert_eq!(
            classify_in_quote(
                QuoteMode::Double,
                '\\',
                Some('"'),
                QuoteDialect::RedactionPwsh
            ),
            QuoteAction::Escaped('"')
        );
        assert_eq!(
            classify_in_quote(QuoteMode::Single, '\'', Some('\''), QuoteDialect::Pwsh),
            QuoteAction::Escaped('\'')
        );
        assert_eq!(
            classify_in_quote(QuoteMode::Single, '\'', Some('\''), QuoteDialect::Bash),
            QuoteAction::Close
        );
        assert_eq!(try_open_quote('$', Some('\''), QuoteDialect::Pwsh), None);
        assert_eq!(
            try_open_quote('$', Some('\''), QuoteDialect::Bash),
            Some((QuoteMode::AnsiCSingle, 2))
        );
    }

    #[test]
    fn strip_outer_quotes_and_token_splitting_preserve_boundaries() {
        assert_eq!(
            strip_outer_quotes(r#""API_KEY=a\"b""#, QuoteDialect::RedactionBash),
            Some(("\"", r#"API_KEY=a\"b"#, "\""))
        );
        assert_eq!(
            strip_outer_quotes(r#""a""b""#, QuoteDialect::RedactionBash),
            None
        );
        assert_eq!(
            strip_outer_quotes("'it''s'", QuoteDialect::RedactionBash),
            Some(("'", "it''s", "'"))
        );
        assert_eq!(
            strip_outer_quotes(r#"$'don\'t'"#, QuoteDialect::RedactionBash),
            Some(("$'", r#"don\'t"#, "'"))
        );
        let tokens = split_quote_aware_tokens(
            r#"echo "a \"b\" 中文"&&API_KEY=secret;echo $'x\'y'"#,
            QuoteDialect::RedactionBash,
        );
        assert_eq!(
            tokens,
            vec![
                ("echo", false),
                (" ", true),
                (r#""a \"b\" 中文""#, false),
                ("&&", false),
                ("API_KEY=secret", false),
                (";", false),
                ("echo", false),
                (" ", true),
                (r#"$'x\'y'"#, false),
            ]
        );
    }
}
