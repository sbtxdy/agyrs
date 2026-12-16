//! Extra preflight for long-lived stdin channels.

use super::super::policy_inline::{
    ScriptLang, extract_inline_scripts, is_python_command, node_invocation, python_invocation,
};
use super::{
    Runtime, SegToken, WRAPPERS, command_stem, is_env_assign, scan_segments, skip_wrapper_prefix,
};
use std::path::Path;

fn interactive_script_evaluates_input(script: &str, lang: ScriptLang) -> bool {
    static COMMON_EXECUTES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)\b(?:eval|exec|InteractiveConsole|InteractiveInterpreter|code\s*\.\s*interact)\s*\(|(?:^|[^.\w])compile\s*\(",
        )
        .expect("valid interactive script pattern")
    });
    static JS_EXECUTES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"\bnew\s+Function\b",
            r"|(?:^|[^.\w])Function\s*\(",
            r#"|\b(?:require|import)\s*\(\s*['"](?:node:)?(?:repl|vm)['"]\s*\)"#,
            r#"|\bfrom\s+['"](?:node:)?(?:repl|vm)['"]"#,
            r"|\brepl\s*\.\s*start\s*\(",
            r"|\bvm\s*\.\s*(?:runIn\w+|Script|compileFunction)\b",
        ))
        .expect("valid interactive JS script pattern")
    });
    static DYNAMIC_EVAL_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:eval|instance_eval|class_eval|module_eval)\b")
            .expect("valid interactive dynamic eval pattern")
    });

    if COMMON_EXECUTES.is_match(script) {
        return true;
    }
    match lang {
        ScriptLang::Js => JS_EXECUTES.is_match(script),
        ScriptLang::Ruby | ScriptLang::Perl => DYNAMIC_EVAL_RE.is_match(script),
        ScriptLang::Python | ScriptLang::Php => false,
    }
}

fn pwsh_evaluates_dynamic_input(command: &str) -> bool {
    static PWSH_DYNAMIC_EXEC: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)\binvokescript\b",
            r"|\bscriptblock\s*\]\s*::\s*create\b",
            r"|\baddscript\s*\(",
            r"|\bpowershell\s*\]\s*::\s*create\b",
            r"|\binvokecommand\s*\.\s*(?:newscriptblock|invokescript|expandstring)\b",
            r"|\bexpandstring\s*\(",
        ))
        .expect("valid PowerShell dynamic execution pattern")
    });
    PWSH_DYNAMIC_EXEC.is_match(command)
}

fn interpreter_reads_data(stem: &str, args: &[SegToken], python: bool) -> bool {
    if python {
        let invocation = python_invocation(args);
        if invocation.interactive {
            return false;
        }
        return match invocation.code {
            Some(script) => !interactive_script_evaluates_input(script, ScriptLang::Python),
            None => invocation.script.is_some_and(|script| {
                matches!(
                    Path::new(script).extension().and_then(|ext| ext.to_str()),
                    Some("py" | "pyw")
                )
            }),
        };
    }
    if matches!(stem, "node" | "nodejs" | "bun") {
        let invocation = node_invocation(args);
        if invocation.interactive {
            return false;
        }
        return if invocation.scripts.is_empty() {
            invocation.script.is_some_and(|script| {
                matches!(
                    Path::new(script).extension().and_then(|ext| ext.to_str()),
                    Some("mjs" | "cjs" | "js" | "ts")
                )
            })
        } else {
            !invocation
                .scripts
                .iter()
                .any(|script| interactive_script_evaluates_input(script, ScriptLang::Js))
        };
    }
    for arg in args.iter().take_while(|t| t.text.starts_with('-')) {
        let flags = arg.text.strip_prefix('-').unwrap_or_default();
        if arg.text == "--interactive" {
            return false;
        }
        if !flags.starts_with('-') {
            if stem == "php" {
                if flags.contains('a') {
                    return false;
                }
            } else if flags.split('c').next().is_some_and(|s| s.contains('i')) {
                return false;
            }
        }
    }
    if let Some((lang, scripts)) = extract_inline_scripts(stem, args) {
        return !scripts
            .iter()
            .any(|s| interactive_script_evaluates_input(s, lang));
    }
    // Accept an explicit script file. Unknown switches can consume a value,
    // so an arbitrary non-option need not be a script.
    let script = args.iter().find(|t| t.text != "--");
    script.is_some_and(|t| {
        !t.text.starts_with('-')
            && matches!(
                Path::new(&t.text).extension().and_then(|ext| ext.to_str()),
                Some("mjs" | "cjs" | "js" | "ts" | "rb" | "pl" | "php")
            )
    })
}

/// A long-lived input pipe must not turn a bare interpreter into a second,
/// unreviewed command channel. Inspect the launch, never user input (which may
/// be confidential, fragmented or valid non-command data). Like the ordinary
/// command gate, this is lexical and cannot sandbox a custom child program.
pub(in crate::session::admission) fn check_interactive_input(
    command: &str,
    runtime: Runtime,
) -> Result<(), String> {
    let denied = || "interactive stdin as executable code".to_string();
    if runtime == Runtime::Python {
        return if interactive_script_evaluates_input(command, ScriptLang::Python) {
            Err(denied())
        } else {
            Ok(())
        };
    }
    if runtime == Runtime::Pwsh && pwsh_evaluates_dynamic_input(command) {
        return Err(denied());
    }
    for seg in scan_segments(command, runtime == Runtime::Pwsh) {
        let tokens = &seg.tokens;
        // '&' starts a separate target segment. A parenthesized expression
        // ends it with no literal target. Plain variable assignments and
        // printing variable data do not use the invocation operator.
        if seg.pwsh_call
            && tokens
                .first()
                .is_none_or(|t| t.text.contains('$') || t.text.starts_with('['))
        {
            return Err(denied());
        }
        let mut idx = 0;
        while let Some(token) = tokens.get(idx) {
            let stem = command_stem(&token.text);
            if !token.quoted
                && (is_env_assign(&token.text)
                    || matches!(
                        stem.as_str(),
                        "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!"
                    ))
            {
                idx += 1;
                continue;
            }
            if matches!(
                stem.as_str(),
                "bash"
                    | "sh"
                    | "zsh"
                    | "dash"
                    | "ash"
                    | "ksh"
                    | "fish"
                    | "cmd"
                    | "pwsh"
                    | "powershell"
                    | "source"
                    | "."
                    | "eval"
                    | "iex"
                    | "invoke-expression"
                    | "xargs"
                    | "coproc"
            ) || (runtime == Runtime::Bash && token.text.contains('$'))
            {
                return Err(denied());
            }
            if WRAPPERS.contains(&stem.as_str()) {
                idx = skip_wrapper_prefix(&stem, tokens, idx + 1)?;
                continue;
            }
            let python = is_python_command(&stem);
            if (python
                || matches!(
                    stem.as_str(),
                    "node" | "nodejs" | "bun" | "deno" | "ruby" | "perl" | "php"
                ))
                && !interpreter_reads_data(&stem, &tokens[idx + 1..], python)
            {
                return Err(denied());
            }
            break;
        }
    }
    Ok(())
}
