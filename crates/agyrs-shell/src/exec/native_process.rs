//! Native Windows runtime preparation for PowerShell 7 (`pwsh.exe`) and Python (`python.exe`).

use crate::env::COMMAND_SCRIPT_ENV;
use crate::exec::bash_process::{
    PreparedCommand, reject_nul_byte, with_env_var, write_temp_command_script,
};
use crate::win32::SpawnSpec;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use std::io;
use std::path::Path;

/// Leave generous headroom inside Win32's 32767-char command line for executable, flags and quoting.
pub const PWSH_INLINE_LIMIT: usize = 24_000;

/// Direct inline `-c` threshold for Python source before switching to a temporary `.py` file.
pub const PYTHON_DIRECT_LIMIT: usize = 7_000;

const PYTHON_FILE_LOADER: &str = concat!(
    "with open(__import__('os').environ.pop('AGYRS_SHELL_COMMAND_SCRIPT'), encoding='utf-8', newline='') as _agyrs_file:\n",
    "    _agyrs_code = compile(_agyrs_file.read(), '<string>', 'exec')\n",
    "del _agyrs_file\n",
    "exec(globals().pop('_agyrs_code'))",
);

const PWSH_STATUS_SETTLEMENT: &str = concat!(
    r#"$agyrsExitCode = if ($?) { 0 } else { "#,
    r#"$agyrsFinalExit = $ExecutionContext.SessionState.PSVariable.GetValue("LASTEXITCODE"); "#,
    r#"if ($agyrsFinalExit -and ![object]::ReferenceEquals($agyrsPreviousExit, $agyrsFinalExit)) { $agyrsFinalExit } else { 1 } }"#,
);

// Let the host flush pending formatting output before it returns the settled exit code.
const PWSH_EXIT_SETTLEMENT: &str = "$host.SetShouldExit($agyrsExitCode)";

pub(super) fn is_pwsh_smart_quote(ch: char) -> bool {
    matches!(ch, '\u{2018}'..='\u{201F}')
}

/// Returns `true` when `command` can be embedded directly inside `try { ... } finally { ... }`
/// without running the slower nested-Base64 + double `[ScriptBlock]::Create` AST rewriter.
///
/// Any script with script-root declarations (`param`, `begin`/`process`/`end`/`clean`, `using`,
/// `#requires`, `class`/`enum`, `trap`), top-level `return`/`break`/`continue`, here-strings,
/// backtick escapes, block comments, interpolated subexpressions `$(` inside `"..."`, smart
/// quotes, or unbalanced braces/quotes conservatively falls back to the AST wrapper.
fn can_use_direct_pwsh_wrapper(command: &str) -> bool {
    if command.contains('\0')
        || command.contains('`')
        || command.contains("<#")
        || command.chars().any(is_pwsh_smart_quote)
    {
        return false;
    }

    let bytes = command.as_bytes();
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_comment {
            if b == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            } else if b == b'$' && bytes.get(i + 1) == Some(&b'(') {
                return false;
            }
            i += 1;
            continue;
        }

        match b {
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b'#' if i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t'
                        | b'\r'
                        | b'\n'
                        | b';'
                        | b'('
                        | b'{'
                        | b'}'
                        | b'|'
                        | b'&'
                        | b')'
                        | b','
                ) =>
            {
                if bytes[i + 1..]
                    .get(..8)
                    .is_some_and(|s| s.eq_ignore_ascii_case(b"requires"))
                {
                    return false;
                }
                in_comment = true;
                i += 1;
            }
            b'@' if matches!(bytes.get(i + 1), Some(b'\'' | b'"')) => return false,
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                let Some(next) = brace_depth.checked_sub(1) else {
                    return false;
                };
                brace_depth = next;
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let prev = i.checked_sub(1).map(|idx| bytes[idx]);
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-'))
                {
                    i += 1;
                }
                let word = &command[start..i];
                if !matches!(prev, Some(b'$' | b'.' | b':' | b'-'))
                    && (is_pwsh_control_flow_keyword(word)
                        || (brace_depth == 0 && is_pwsh_ast_only_keyword(word)))
                {
                    return false;
                }
            }
            _ => i += 1,
        }
    }

    !in_single && !in_double && brace_depth == 0
}

fn is_pwsh_control_flow_keyword(word: &str) -> bool {
    word.eq_ignore_ascii_case("return")
        || word.eq_ignore_ascii_case("break")
        || word.eq_ignore_ascii_case("continue")
}

fn is_pwsh_ast_only_keyword(word: &str) -> bool {
    const KEYWORDS: [&str; 12] = [
        "param",
        "begin",
        "process",
        "end",
        "clean",
        "dynamicparam",
        "using",
        "trap",
        "class",
        "enum",
        "cmdletbinding",
        "outputtype",
    ];
    KEYWORDS.iter().any(|kw| word.eq_ignore_ascii_case(kw))
}

/// Build the lightweight PowerShell 7 host wrapper preserving block exit-code
/// settlement (`begin`/`process`/`end`/`clean`), UTF-8 console encoding, and conditional
/// line-by-line pipeline stdin binding (`$input`, `ValueFromPipeline`, outer `$_`/`$PSItem`).
pub fn build_pwsh_source(command: &str, has_stdin: bool) -> String {
    if !has_stdin && can_use_direct_pwsh_wrapper(command) {
        return build_pwsh_direct_source(command);
    }
    build_pwsh_ast_source(command, has_stdin)
}

fn build_pwsh_direct_source(command: &str) -> String {
    let mut out = String::with_capacity(command.len() + 520);
    out.push_str(
        "$ErrorActionPreference = 'Stop'\n\
$ProgressPreference = 'SilentlyContinue'\n\
[Console]::InputEncoding = [Console]::OutputEncoding = $OutputEncoding\n\
$agyrsExitCode = 0\n\
$agyrsPreviousExit = $null\n\
$ExecutionContext.InvokeCommand.PostCommandLookupAction = {\n\
  $script:agyrsPreviousExit = $ExecutionContext.SessionState.PSVariable.GetValue(\"LASTEXITCODE\")\n\
}\n\
try {\n",
    );
    out.push_str(command);
    if !command.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("} finally { ");
    out.push_str(PWSH_STATUS_SETTLEMENT);
    out.push_str(" }\n");
    out.push_str(PWSH_EXIT_SETTLEMENT);
    out
}

fn build_pwsh_ast_source(command: &str, has_stdin: bool) -> String {
    let encoded_body = BASE64_STANDARD.encode(command.as_bytes());
    let decode_line = format!(
        "  $body = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded_body}'))"
    );
    let finally_line = format!("    }} else {{ ' }} finally {{ {PWSH_STATUS_SETTLEMENT} }}' }}");

    let mut lines: Vec<&str> = vec![
        "$ErrorActionPreference = 'Stop'",
        "$ProgressPreference = 'SilentlyContinue'",
        "[Console]::InputEncoding = [Console]::OutputEncoding = $OutputEncoding",
        "$agyrsScript = & {",
        &decode_line,
        "  $script = [ScriptBlock]::Create($body)",
        "  $blocks = [Collections.Generic.List[object]]::new(4)",
        "  foreach ($b in $script.Ast.BeginBlock, $script.Ast.ProcessBlock, $script.Ast.EndBlock, $script.Ast.CleanBlock) {",
        "    if ($null -ne $b -and $b.Statements.Count) { [void]$blocks.Add($b) }",
        "  }",
        "  if ($blocks.Count -gt 1) {",
        "    $blocks.Sort([Comparison[object]]{ param($a, $b) $b.Extent.StartOffset.CompareTo($a.Extent.StartOffset) })",
        "  }",
        "  foreach ($block in $blocks) {",
        "    $at = $block.Extent.EndOffset",
        "    $suffix = if ($block.BlockKind -eq 'Clean') {",
        "      ' } catch { if (!$agyrsExitCode) { $agyrsExitCode = 1 }; throw }'",
        &finally_line,
        "    if ($block.Unnamed) { $suffix = [Environment]::NewLine + $suffix } else { $at-- }",
        "    $first = $block.Statements[0].Extent.StartOffset",
        "    foreach ($trap in $block.Traps) { $first = [Math]::Min($first, $trap.Extent.StartOffset) }",
        "    $body = $body.Insert($at, $suffix)",
        "    $body = $body.Insert($first, 'try { ')",
        "  }",
        "  [ScriptBlock]::Create($body)",
        "}",
        "$agyrsExitCode = 0",
        "$agyrsPreviousExit = $null",
        "$ExecutionContext.InvokeCommand.PostCommandLookupAction = {",
        "  $script:agyrsPreviousExit = $ExecutionContext.SessionState.PSVariable.GetValue(\"LASTEXITCODE\")",
        "}",
    ];

    if has_stdin {
        lines.extend([
            "$agyrsUsesInput = $agyrsScript.Ast.Find({ param($node) $node -is [Management.Automation.Language.VariableExpressionAst] -and $node.VariablePath.UserPath -match '^(?:(?:local|script|global|private|variable):)?input$' }, $false)",
            "if (!$agyrsUsesInput -and $agyrsScript.Ast.ParamBlock.Parameters.Count) {",
            "  $agyrsUsesInput = & {",
            "    ${function:agyrsPipelineProbe} = $agyrsScript",
            "    $metadata = [Management.Automation.CommandMetadata]::new((Get-Item Function:agyrsPipelineProbe))",
            "    foreach ($parameter in $metadata.Parameters.get_Values()) {",
            "      if ($parameter.ParameterSets.get_Values().ValueFromPipeline -contains $true) { return $true }",
            "    }",
            "  }",
            "}",
            "if (!$agyrsUsesInput -and $agyrsScript.Ast.ProcessBlock) {",
            "  $agyrsItemName = '^(?:(?:local|script|global|private|variable):)?(?:_|PSItem)$'",
            "  $agyrsUsesInput = $agyrsScript.Ast.ProcessBlock.Find({",
            "    param($node)",
            "    if ($node -isnot [Management.Automation.Language.VariableExpressionAst] -or $node.VariablePath.UserPath -notmatch $agyrsItemName) { return $false }",
            "    for ($cur = $node; $null -ne $cur.Parent -and ![object]::ReferenceEquals($cur.Parent, $agyrsScript.Ast.ProcessBlock); $cur = $cur.Parent) {",
            "      $p = $cur.Parent",
            "      if ($p -is [Management.Automation.Language.CatchClauseAst] -or $p -is [Management.Automation.Language.TrapStatementAst]) { return $false }",
            "      if ($p -is [Management.Automation.Language.SwitchStatementAst] -and $cur -ne $p.Condition) { return $false }",
            "      if ($p -is [Management.Automation.Language.ForEachStatementAst] -and $p.Variable.VariablePath.UserPath -match $agyrsItemName -and $cur -ne $p.Condition) { return $false }",
            "    }",
            "    $true",
            "  }, $false)",
            "}",
            "if ($agyrsUsesInput) {",
            "  & { while ($null -ne ($line = [Console]::ReadLine())) { $line } } | . $agyrsScript",
            "} else { . $agyrsScript }",
        ]);
    } else {
        lines.push(". $agyrsScript");
    }

    lines.push(PWSH_EXIT_SETTLEMENT);
    lines.join("\n")
}

/// Encode a PowerShell source string as UTF-16LE Base64 for `-EncodedCommand`.
pub fn encode_pwsh_utf16le_base64(source: &str) -> String {
    let mut utf16le = Vec::with_capacity(source.len().saturating_mul(2));
    for unit in source.encode_utf16() {
        utf16le.extend_from_slice(&unit.to_le_bytes());
    }
    BASE64_STANDARD.encode(&utf16le)
}

/// Prepare a `SpawnSpec` for PowerShell 7 (`pwsh.exe`), using UTF-16LE `-EncodedCommand` for short
/// scripts and a tracked temporary `.ps1` file for long scripts.
pub fn prepare_pwsh_spawn(
    pwsh_path: &Path,
    command: &str,
    cwd: &Path,
    env: Vec<(String, String)>,
    has_stdin: bool,
    merge_stderr: bool,
) -> io::Result<PreparedCommand> {
    reject_nul_byte(command)?;

    let source = build_pwsh_source(command, has_stdin);
    let mut args = vec![
        "-NoLogo".to_string(),
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-OutputFormat".to_string(),
        "Text".to_string(),
    ];

    let utf16_bytes = source.encode_utf16().count().saturating_mul(2);
    let encoded_len = utf16_bytes.div_ceil(3).saturating_mul(4);
    let temp_script = if encoded_len <= PWSH_INLINE_LIMIT {
        args.push("-EncodedCommand".to_string());
        args.push(encode_pwsh_utf16le_base64(&source));
        None
    } else {
        let script_path = write_temp_command_script("ps1", &source)?;
        args.push("-File".to_string());
        args.push(script_path.to_string_lossy().into_owned());
        Some(script_path)
    };

    Ok(PreparedCommand {
        spec: SpawnSpec {
            executable: pwsh_path.to_path_buf(),
            args,
            cwd: cwd.to_path_buf(),
            env,
            has_stdin,
            merge_stderr,
            use_job: true,
        },
        temp_script,
    })
}

/// Prepare a `SpawnSpec` for native Python (`python.exe`), using `-X utf8 -u -c` directly up to
/// `PYTHON_DIRECT_LIMIT` (7000 bytes) and a tracked temporary `.py` file loaded via `compile(..., '<string>', 'exec')`
/// beyond that threshold.
pub fn prepare_python_spawn(
    python_path: &Path,
    command: &str,
    cwd: &Path,
    env: Vec<(String, String)>,
    has_stdin: bool,
    merge_stderr: bool,
) -> io::Result<PreparedCommand> {
    reject_nul_byte(command)?;

    let mut args = vec![
        "-X".to_string(),
        "utf8".to_string(),
        "-u".to_string(),
        "-c".to_string(),
    ];

    let (final_env, temp_script) = if command.len() <= PYTHON_DIRECT_LIMIT {
        args.push(command.to_string());
        (env, None)
    } else {
        let script_path = write_temp_command_script("py", command)?;
        let env_with_script = with_env_var(
            env,
            COMMAND_SCRIPT_ENV,
            script_path.to_string_lossy().into_owned(),
        );
        args.push(PYTHON_FILE_LOADER.to_string());
        (env_with_script, Some(script_path))
    };

    Ok(PreparedCommand {
        spec: SpawnSpec {
            executable: python_path.to_path_buf(),
            args,
            cwd: cwd.to_path_buf(),
            env: final_env,
            has_stdin,
            merge_stderr,
            use_job: true,
        },
        temp_script,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_inline_and_file_pwsh_commands() {
        let pwsh = Path::new(r"C:\Program Files\PowerShell\7\pwsh.exe");
        let cwd = std::env::temp_dir();

        let short =
            prepare_pwsh_spawn(pwsh, "Write-Output 'hello'", &cwd, Vec::new(), false, false)
                .unwrap();
        assert!(short.temp_script.is_none());
        assert_eq!(
            &short.spec.args[..5],
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-OutputFormat",
                "Text"
            ]
        );
        assert_eq!(short.spec.args[5], "-EncodedCommand");
        let decoded_bytes = BASE64_STANDARD.decode(&short.spec.args[6]).unwrap();
        let units: Vec<u16> = decoded_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&p| u16::from_le_bytes(p))
            .collect();
        let decoded_src = String::from_utf16(&units).unwrap();
        assert!(decoded_src.contains("$ProgressPreference = 'SilentlyContinue'"));
        assert!(decoded_src.ends_with(PWSH_EXIT_SETTLEMENT));
        // Plain command without stdin takes the single-pass direct wrapper (no nested Base64/AST).
        assert!(!decoded_src.contains("FromBase64String"));
        assert!(!decoded_src.contains("CleanBlock"));
        assert!(!decoded_src.contains("ValueFromPipeline"));
        assert!(decoded_src.contains("Write-Output 'hello'"));

        // Block-scoped scripts fall back to the full AST wrapper preserving CleanBlock handling.
        let clean_src = build_pwsh_source("end { 'ok' }\nclean { throw 'boom' }", false);
        assert!(clean_src.ends_with(PWSH_EXIT_SETTLEMENT));
        assert!(clean_src.contains("CleanBlock"));
        assert!(clean_src.contains("FromBase64String"));

        // With stdin enabled, pipeline probe code is included.
        let with_stdin = build_pwsh_source("process { $_ }", true);
        assert!(with_stdin.contains("ValueFromPipeline"));
        assert!(with_stdin.contains("[Console]::ReadLine()"));

        // Conservative fallback checks for script-root keywords and syntax hazards.
        assert!(can_use_direct_pwsh_wrapper(
            "Get-ChildItem | ForEach-Object { $_.Name } # trailing comment"
        ));
        assert!(can_use_direct_pwsh_wrapper("Write-Output 'clean return'"));
        assert!(!can_use_direct_pwsh_wrapper("param($x)\n$x"));
        assert!(!can_use_direct_pwsh_wrapper("return 42"));
        assert!(!can_use_direct_pwsh_wrapper("#requires -Version 7"));
        assert!(!can_use_direct_pwsh_wrapper("Write-Output \"$(1 + 1)\""));
        assert!(!can_use_direct_pwsh_wrapper("Write-Output `\"hi`\""));
        assert!(!can_use_direct_pwsh_wrapper("} finally {"));
        assert!(!can_use_direct_pwsh_wrapper("@'\nhere\n'@"));
        assert!(!can_use_direct_pwsh_wrapper(
            "if ($true) { cmd /c exit 7; return }"
        ));
        assert!(!can_use_direct_pwsh_wrapper(
            "try { cmd /c exit 7; return } finally {}"
        ));
        assert!(!can_use_direct_pwsh_wrapper(
            "if ($true) { cmd /c exit 7; break }"
        ));
        assert!(!can_use_direct_pwsh_wrapper("echo foo#bar; param($x)"));
        assert!(!can_use_direct_pwsh_wrapper(
            "curl https://example.com/#frag; return"
        ));

        // Long command spills to .ps1
        let long_cmd = format!("Write-Output '{}'", "x".repeat(9_000));
        let long = prepare_pwsh_spawn(pwsh, &long_cmd, &cwd, Vec::new(), false, false).unwrap();
        let script = long
            .temp_script
            .expect("long pwsh command must spill to .ps1");
        assert!(script.exists());
        assert_eq!(long.spec.args[5], "-File");
        assert_eq!(long.spec.args[6], script.to_string_lossy());
        let _ = std::fs::remove_file(&script);
    }

    #[test]
    fn prepares_inline_and_file_python_commands() {
        let py = Path::new(r"C:\Python312\python.exe");
        let cwd = std::env::temp_dir();

        let short =
            prepare_python_spawn(py, "print(1 + 1)", &cwd, Vec::new(), false, false).unwrap();
        assert!(short.temp_script.is_none());
        assert_eq!(
            short.spec.args,
            vec!["-X", "utf8", "-u", "-c", "print(1 + 1)"]
        );

        let long_src = format!(
            "s = '{}'\nprint(len(s))",
            "y".repeat(PYTHON_DIRECT_LIMIT + 100)
        );
        let long = prepare_python_spawn(py, &long_src, &cwd, Vec::new(), false, false).unwrap();
        let script = long
            .temp_script
            .expect("long python source must spill to .py");
        assert!(script.exists());
        assert!(long.spec.args[4].contains("compile(_agyrs_file.read(), '<string>', 'exec')"));
        assert!(
            long.spec
                .env
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case(COMMAND_SCRIPT_ENV)
                    && v == &script.to_string_lossy())
        );
        let _ = std::fs::remove_file(&script);
    }
}
