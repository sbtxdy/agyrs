//! Lightweight command classification used by diagnostics and verify-compaction.
//!
//! This module deliberately has no process-launching or PATH-resolution behavior. It only
//! recognizes a literal argv-shaped command so callers can choose a presentation hint while
//! execution always remains on the real shell path.

use crate::exec::native_process::is_pwsh_smart_quote;
use crate::exec::runtimes::Runtime;
use crate::shared::shell_lex::QuoteDialect;
use crate::shared::win_path::{has_drive_root_prefix, is_bare_drive};

fn bash_path_separator(token: &str, next: Option<char>) -> bool {
    let path = if token.starts_with('-') {
        token.split_once('=').map_or(token, |(_, path)| path)
    } else {
        token
    };
    (is_bare_drive(path) || has_drive_root_prefix(path))
        && next.is_some_and(|ch| !QuoteDialect::Bash.is_double_quote_escape('\\', ch))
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
        Runtime::Pwsh => ch.is_whitespace() || matches!(ch, ',' | '@' | '%'),
        _ => true,
    }
}

/// Tokenize a single-line simple command with zero expansions/metacharacters.
pub(crate) fn parse_simple_command(
    command: &str,
    runtime: Runtime,
) -> Option<(String, Vec<String>, bool)> {
    if !matches!(runtime, Runtime::Bash | Runtime::Pwsh) {
        return None;
    }

    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut closed_quote = false;
    let mut bash_quoted_path = false;
    let mut chars = command.chars().peekable();

    while let Some(ch) = chars.next() {
        // PowerShell recognizes typographic delimiters even inside ASCII quotes.
        if runtime == Runtime::Pwsh && is_pwsh_smart_quote(ch) {
            return None;
        }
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
                    || (runtime == Runtime::Bash && ch == '!')
                {
                    return None;
                } else {
                    if runtime == Runtime::Bash && ch == '\\' {
                        if !bash_path_separator(&cur, chars.peek().copied()) {
                            return None;
                        }
                        bash_quoted_path = true;
                    }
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
    Some((cmd, tokens, bash_quoted_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_literal_argv_and_rejects_shell_syntax() {
        assert_eq!(
            parse_simple_command("cargo test", Runtime::Bash).map(|v| (v.0, v.1)),
            Some(("cargo".into(), vec!["test".into()]))
        );
        assert!(parse_simple_command("cargo test | head", Runtime::Bash).is_none());
        assert!(parse_simple_command("Get-ChildItem", Runtime::Pwsh).is_some());
        assert!(parse_simple_command("git `x`", Runtime::Pwsh).is_none());
    }
}
