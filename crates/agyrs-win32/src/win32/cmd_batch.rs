//! BatBadBut-hardened `cmd.exe /D /E:ON /V:OFF /S /C` command-line construction for `.bat`/`.cmd` shims,
//! Win32/MSYS2 argv quoting, and UTF-16 command-line length enforcement.

use std::io;
use std::path::Path;

use super::handle::ensure_os_str_no_interior_nul;

/// CreateProcessW allows 32,767 UTF-16 code units including the terminating NUL.
/// All checks below measure the command line before that terminator is appended.
pub const MAX_WIN32_CMDLINE_UTF16: usize = 32_767 - 1;

/// Maximum `cmd.exe` command line length in UTF-16 code units (excluding trailing NUL).
pub const MAX_CMD_EXE_CMDLINE_UTF16: usize = 8_191;

/// Characters that require quoting at the Win32 `CreateProcessW` boundary so MSYS2 `build_argv`
/// passes the exact literal string without whitespace splitting, glob expansion, or `@file` parsing.
const QUOTE_TRIGGERS: &[char] = &[
    ' ', '\t', '"', '\r', '\n', '\x0B', '\x0C', '\'', '@', '*', '?', '[', '{',
];

pub(super) fn needs_win32_quotes(value: &str) -> bool {
    value.is_empty() || value.chars().any(|c| QUOTE_TRIGGERS.contains(&c))
}

/// Quote a single Win32 argument using MSVC CRT backslash rules.
pub(super) fn quote_win32_arg(value: &str) -> String {
    if !needs_win32_quotes(value) {
        return value.to_string();
    }
    let mut result = String::with_capacity(value.len() + 2);
    result.push('"');
    let mut slashes: usize = 0;
    for ch in value.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        let repeat = if ch == '"' { 2 * slashes + 1 } else { slashes };
        for _ in 0..repeat {
            result.push('\\');
        }
        result.push(ch);
        slashes = 0;
    }
    for _ in 0..(2 * slashes) {
        result.push('\\');
    }
    result.push('"');
    result
}

/// Count quoted argv and the separator before each argument without joining them.
pub(super) fn win32_command_line_fits(program: &str, args: &[String]) -> bool {
    let mut units = quote_win32_arg(program).encode_utf16().count();
    for arg in args {
        units += 1 + quote_win32_arg(arg).encode_utf16().count();
        if units > MAX_WIN32_CMDLINE_UTF16 {
            return false;
        }
    }
    units <= MAX_WIN32_CMDLINE_UTF16
}

/// Validates that `cmdline` does not exceed `max_units` UTF-16 code units.
pub(super) fn check_cmdline_utf16_limit(
    cmdline: &str,
    max_units: usize,
    label: &str,
) -> io::Result<()> {
    if cmdline.encode_utf16().count() > max_units {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} exceeds {max_units} UTF-16 code units"),
        ));
    }
    Ok(())
}

fn append_cmd_batch_arg(out: &mut String, arg: &str) -> io::Result<()> {
    if arg
        .chars()
        .any(|c| matches!(c, '"' | '\r' | '\n' | '\0') || (c.is_control() && c != '\t'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cmd.exe batch argument must not contain '\"' or unsafe control characters",
        ));
    }
    let needs_quote = arg.is_empty()
        || arg.chars().any(|c| {
            c == ' '
                || c == '\t'
                || matches!(
                    c,
                    '&' | '|' | '<' | '>' | '(' | ')' | '^' | '%' | '!' | ';' | ',' | '='
                )
        });
    if !needs_quote {
        out.push_str(arg);
        return Ok(());
    }

    out.push('"');
    for ch in arg.chars() {
        if ch == '%' {
            // Inside `"..."` under `cmd.exe /D /S /C`, `%%cd:~,%` evaluates to a literal `%`.
            out.push_str("%%cd:~,%");
        } else {
            out.push(ch);
        }
    }
    // Double trailing backslashes so MSVC / CommandLineToArgvW treats them literally before `"`.
    let trailing_slashes = arg.bytes().rev().take_while(|&b| b == b'\\').count();
    for _ in 0..trailing_slashes {
        out.push('\\');
    }
    out.push('"');
    Ok(())
}

/// Builds a BatBadBut-hardened `cmd.exe /D /E:ON /V:OFF /S /C ""batch_path" ..."` command line.
pub fn build_cmd_batch_command_line(
    cmd_exe: &Path,
    batch_path: &Path,
    args: &[String],
) -> io::Result<String> {
    ensure_os_str_no_interior_nul(cmd_exe.as_os_str(), "cmd_exe")?;
    ensure_os_str_no_interior_nul(batch_path.as_os_str(), "batch_path")?;

    let exe_display = cmd_exe.to_string_lossy();
    if exe_display.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cmd_exe must not contain CR, LF, or NUL",
        ));
    }

    let batch_str = batch_path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "batch_path must be valid UTF-8",
        )
    })?;
    if batch_str.is_empty()
        || batch_str.ends_with('\\')
        || batch_str.chars().any(|c| {
            c.is_control() || matches!(c, '"' | '%' | '!' | '&' | '|' | '<' | '>' | '(' | ')' | '^')
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "batch_path contains unsafe or unsupported characters for cmd.exe",
        ));
    }

    let mut cmdline = quote_win32_arg(&exe_display);
    cmdline.push_str(" /D /E:ON /V:OFF /S /C \"\"");
    cmdline.push_str(batch_str);
    cmdline.push('"');
    for arg in args {
        cmdline.push(' ');
        append_cmd_batch_arg(&mut cmdline, arg)?;
    }
    cmdline.push('"');

    check_cmdline_utf16_limit(
        &cmdline,
        MAX_CMD_EXE_CMDLINE_UTF16,
        "cmd.exe batch command line",
    )?;
    Ok(cmdline)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::Path;

    use super::*;

    #[test]
    fn builds_safe_command_lines_for_plain_empty_space_backslash_and_metachar_args() {
        let cmd = Path::new(r"C:\Windows\System32\cmd.exe");
        let shim = Path::new(r"C:\My Tools\sub;1,2=3.~_-\tool-v1.cmd");
        let args = vec![
            "plain".to_string(),
            String::new(),
            "hello world".to_string(),
            "tab\targ".to_string(),
            r"C:\foo bar\".to_string(),
            r"C:\plain_trail\".to_string(),
            r"C:\two_slashes\\".to_string(),
            "100%".to_string(),
            "%%".to_string(),
            "%1".to_string(),
            "%PATH%".to_string(),
            "!PATH!".to_string(),
            "a&|<>()^;=,b".to_string(),
            r"trail_pct_slash%\".to_string(),
            r"slash_pct\%".to_string(),
        ];

        let built = build_cmd_batch_command_line(cmd, shim, &args)
            .expect("valid batch command line should succeed");
        let expected = concat!(
            r#"C:\Windows\System32\cmd.exe /D /E:ON /V:OFF /S /C ""C:\My Tools\sub;1,2=3.~_-\tool-v1.cmd" "#,
            r#"plain "" "hello world" "tab	arg" "C:\foo bar\\" C:\plain_trail\ "#,
            r#"C:\two_slashes\\ "100%%cd:~,%" "%%cd:~,%%%cd:~,%" "%%cd:~,%1" "#,
            r#""%%cd:~,%PATH%%cd:~,%" "!PATH!" "a&|<>()^;=,b" "#,
            r#""trail_pct_slash%%cd:~,%\\" "slash_pct\%%cd:~,%"""#
        );
        assert_eq!(built, expected);
    }

    #[test]
    fn allows_forward_slashes_and_quotes_cmd_exe_with_spaces() {
        let cmd = Path::new(r"C:\Custom Dir\cmd.exe");
        let shim = Path::new("C:/Tools/run_shim.cmd");
        let built = build_cmd_batch_command_line(cmd, shim, &[])
            .expect("forward slashes in batch_path and spaces in cmd_exe should succeed");
        assert_eq!(
            built,
            r#""C:\Custom Dir\cmd.exe" /D /E:ON /V:OFF /S /C ""C:/Tools/run_shim.cmd"""#
        );
    }

    #[test]
    fn rejects_forbidden_characters_in_args_batch_path_and_cmd_exe() {
        let cmd = Path::new(r"C:\Windows\System32\cmd.exe");
        let shim = Path::new(r"C:\tools\run.cmd");

        for bad_arg in [
            "a\"b", "a\rb", "a\nb", "a\0b", "a\x0Bb", "a\x0Cb", "a\x1Ab", "a\x1Bb",
        ] {
            let err = build_cmd_batch_command_line(cmd, shim, &[bad_arg.to_string()])
                .expect_err("unsafe arg must be rejected");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }

        for bad_batch in [
            "",
            r"C:\tools\",
            r#"C:\tools\bad".cmd"#,
            r"C:\tools\bad%VAR%.cmd",
            r"C:\tools\bad!VAR!.cmd",
            r"C:\tools\bad&calc.cmd",
            r"C:\tools\bad|calc.cmd",
            r"C:\tools\bad<in.cmd",
            r"C:\tools\bad>out.cmd",
            r"C:\tools\bad(1).cmd",
            r"C:\tools\bad)1.cmd",
            r"C:\tools\bad^1.cmd",
            "C:\\tools\\bad\r.cmd",
            "C:\\tools\\bad\n.cmd",
            "C:\\tools\\bad\t.cmd",
            "C:\\tools\\bad\0.cmd",
        ] {
            let err = build_cmd_batch_command_line(cmd, Path::new(bad_batch), &[])
                .expect_err("unsafe batch_path must be rejected");
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "batch_path {bad_batch:?} should fail with InvalidInput"
            );
        }

        let invalid_utf8 = OsString::from_wide(&[b'C' as u16, b':' as u16, 0xD800]);
        let non_utf8_err = build_cmd_batch_command_line(cmd, Path::new(&invalid_utf8), &[])
            .expect_err("non-UTF-8 batch_path must be rejected");
        assert_eq!(non_utf8_err.kind(), io::ErrorKind::InvalidInput);

        for bad_cmd in ["cmd\r.exe", "cmd\n.exe", "cmd\0.exe"] {
            let err = build_cmd_batch_command_line(Path::new(bad_cmd), shim, &[])
                .expect_err("unsafe cmd_exe must be rejected");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn enforces_8191_utf16_boundary_and_counts_utf16_code_units() {
        let cmd = Path::new(r"C:\Windows\System32\cmd.exe");
        let shim = Path::new(r"C:\tools\run.cmd");
        let base = build_cmd_batch_command_line(cmd, shim, &[]).expect("base should build");
        let base_units = base.encode_utf16().count();
        // Adding one plain arg adds 1 space + arg UTF-16 units.
        let exact_arg_units = MAX_CMD_EXE_CMDLINE_UTF16 - base_units - 1;

        let ok_exact = build_cmd_batch_command_line(cmd, shim, &["a".repeat(exact_arg_units)])
            .expect("8191 UTF-16 code units must be accepted");
        assert_eq!(ok_exact.encode_utf16().count(), MAX_CMD_EXE_CMDLINE_UTF16);

        let err_over = build_cmd_batch_command_line(cmd, shim, &["a".repeat(exact_arg_units + 1)])
            .expect_err("8192 UTF-16 code units must be rejected");
        assert_eq!(err_over.kind(), io::ErrorKind::InvalidInput);
        assert!(err_over.to_string().contains("8191"));

        // 3-byte UTF-8 BMP char ('中' = 1 UTF-16 code unit): >8191 UTF-8 bytes but <=8191 UTF-16 units.
        let bmp_ok = build_cmd_batch_command_line(cmd, shim, &["中".repeat(exact_arg_units)])
            .expect("BMP chars fitting in 8191 UTF-16 units must pass despite >8191 UTF-8 bytes");
        assert_eq!(bmp_ok.encode_utf16().count(), MAX_CMD_EXE_CMDLINE_UTF16);
        assert!(bmp_ok.len() > MAX_CMD_EXE_CMDLINE_UTF16);

        // Surrogate pair ('🚀' = 2 UTF-16 code units): <=8191 scalar chars, >8191 UTF-16 units.
        let rocket_count = (exact_arg_units / 2) + 1;
        assert!(rocket_count + base_units + 1 < MAX_CMD_EXE_CMDLINE_UTF16);
        let surrogate_err = build_cmd_batch_command_line(cmd, shim, &["🚀".repeat(rocket_count)])
            .expect_err("surrogate pairs pushing total over 8191 UTF-16 units must fail");
        assert_eq!(surrogate_err.kind(), io::ErrorKind::InvalidInput);
    }
}
