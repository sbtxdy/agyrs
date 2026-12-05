//! Git Bash (MSYS2) process preparation: direct `-c`/`-lc -- <command>` argv transport,
//! environment-variable single-process `builtin eval` transport for short Windows `\\`/over-budget
//! non-login commands, and temporary script transport for larger or profile-isolated commands.

use crate::env::{COMMAND_SCRIPT_ENV, COMMAND_SOURCE_ENV};
use crate::output::write_command_script;
use crate::win32::SpawnSpec;
use std::io;
use std::path::{Path, PathBuf};

/// Direct command-line UTF-8 + quoting budget (7000 bytes).
pub const MAX_DIRECT_COMMAND_BYTES: usize = 7_000;

/// Single-variable environment transport cap (16 KiB UTF-8, safely under Win32's 32767-char limit).
pub const MAX_ENV_COMMAND_BYTES: usize = 16 * 1024;

/// MSYS2 Bash-to-Bash `exec` argv transport cap (1 MiB); larger commands use top-level `builtin eval`.
pub const MSYS_EXEC_ARGUMENT_BYTES: usize = 1024 * 1024;

const EVALUATE_ENV_SCRIPT: &str = concat!(
    r#"BASH_EXECUTION_STRING=$AGYRS_SHELL_COMMAND_SOURCE && unset -v AGYRS_SHELL_COMMAND_SOURCE"#,
    r#" && : "$0" && builtin eval -- "$BASH_EXECUTION_STRING""#,
);

const EVALUATE_SCRIPT: &str = concat!(
    r#"BASH_EXECUTION_STRING=$(<"$AGYRS_SHELL_COMMAND_SCRIPT") && unset -v AGYRS_SHELL_COMMAND_SCRIPT"#,
    r#" && BASH_EXECUTION_STRING=${BASH_EXECUTION_STRING%.} && : "$0" && builtin eval -- "$BASH_EXECUTION_STRING""#,
);

/// Prepared process spawn specification paired with any active temporary script file to clean up on exit.
#[derive(Debug, Clone)]
pub struct PreparedCommand {
    pub spec: SpawnSpec,
    pub temp_script: Option<PathBuf>,
}

/// Reject command source containing interior NUL bytes before preparing any runtime launch.
pub(crate) fn reject_nul_byte(command: &str) -> io::Result<()> {
    if command.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Command source contains a null byte.",
        ));
    }
    Ok(())
}

/// Write a temporary command script with a standardized `SCRIPT_UNAVAILABLE:` diagnostic error.
pub(crate) fn write_temp_command_script(ext: &str, content: &str) -> io::Result<PathBuf> {
    write_command_script(ext, content).map_err(|msg| {
        io::Error::other(format!(
            "SCRIPT_UNAVAILABLE: The command could not be written to a temporary script: {msg}"
        ))
    })
}

/// Insert or replace `key` (Windows case-insensitively) inside `env`, inheriting the current process
/// environment first if `env` was empty so adding one variable never wipes `PATH`/`SystemRoot`.
pub(crate) fn with_env_var(
    mut env: Vec<(String, String)>,
    key: &str,
    value: String,
) -> Vec<(String, String)> {
    if env.is_empty() {
        env = std::env::vars().collect();
    }
    env.retain(|(k, _)| !k.eq_ignore_ascii_case(key));
    env.push((key.to_string(), value));
    env
}

pub(crate) fn has_non_empty_env(env: &[(String, String)], key: &str) -> bool {
    if env.is_empty() {
        std::env::var_os(key).is_some_and(|v| !v.is_empty())
    } else {
        env.iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .is_some_and(|(_, v)| !v.is_empty())
    }
}

/// Prepare a `SpawnSpec` for Git Bash (`bash.exe`), selecting direct `-c`/`-lc`, env `builtin eval`,
/// or temporary script transport while preserving Win32 32,767-char limits, consecutive `\\`,
/// trailing newlines, and `login`/`BASH_ENV` profile isolation.
pub fn prepare_bash_spawn(
    bash_path: &Path,
    command: &str,
    login: bool,
    cwd: &Path,
    env: Vec<(String, String)>,
    has_stdin: bool,
    merge_stderr: bool,
) -> io::Result<PreparedCommand> {
    reject_nul_byte(command)?;

    let flag = if login { "-lc" } else { "-c" };
    let bytes = command.len();
    let escapes = if bytes <= MAX_DIRECT_COMMAND_BYTES {
        command.bytes().filter(|&b| b == b'"' || b == b'\\').count()
    } else {
        0
    };
    let quoted_bytes = bytes.saturating_add(escapes);
    let has_double_backslash = command.contains(r"\\");

    let (args, final_env, temp_script) =
        if quoted_bytes <= MAX_DIRECT_COMMAND_BYTES && !has_double_backslash {
            (
                vec![flag.to_string(), "--".to_string(), command.to_string()],
                env,
                None,
            )
        } else {
            // Login profiles and BASH_ENV run before `-c` evaluates; keep `-p` loader isolation in those cases.
            let profile_isolated = login || has_non_empty_env(&env, "BASH_ENV");
            if !profile_isolated && bytes <= MAX_ENV_COMMAND_BYTES {
                (
                    vec![
                        flag.to_string(),
                        "--".to_string(),
                        EVALUATE_ENV_SCRIPT.to_string(),
                    ],
                    with_env_var(env, COMMAND_SOURCE_ENV, command.to_string()),
                    None,
                )
            } else {
                // Trailing `.` sentinel ensures Bash `$(<file)` command substitution preserves trailing newlines.
                let mut payload = String::with_capacity(command.len() + 1);
                payload.push_str(command);
                payload.push('.');

                let script_path = write_temp_command_script("sh", &payload)?;
                let posix_script_path = script_path.to_string_lossy().replace('\\', "/");
                let final_env = with_env_var(env, COMMAND_SCRIPT_ENV, posix_script_path);
                let args = if !profile_isolated || bytes > MSYS_EXEC_ARGUMENT_BYTES {
                    vec![
                        flag.to_string(),
                        "--".to_string(),
                        EVALUATE_SCRIPT.to_string(),
                    ]
                } else {
                    let loader = format!(
                        "AGYRS_SHELL_COMMAND_SCRIPT=$(<\"$AGYRS_SHELL_COMMAND_SCRIPT\") || exit 1\n\
                         set -- \"$AGYRS_SHELL_COMMAND_SCRIPT\"\n\
                         unset AGYRS_SHELL_COMMAND_SCRIPT\n\
                         exec \"$BASH\" {flag} -- \"${{1%.}}\""
                    );
                    vec!["-p".to_string(), "-c".to_string(), loader]
                };
                (args, final_env, Some(script_path))
            }
        };

    Ok(PreparedCommand {
        spec: SpawnSpec {
            executable: bash_path.to_path_buf(),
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
    fn prepares_direct_and_script_bash_commands() {
        let bash = Path::new(r"C:\Program Files\Git\usr\bin\bash.exe");
        let cwd = std::env::temp_dir();

        // Direct short command
        let direct =
            prepare_bash_spawn(bash, "echo hi", false, &cwd, Vec::new(), false, false).unwrap();
        assert!(direct.temp_script.is_none());
        assert_eq!(direct.spec.args, vec!["-c", "--", "echo hi"]);
        assert!(direct.spec.use_job);

        // Login flag
        let login = prepare_bash_spawn(bash, "-echo", true, &cwd, Vec::new(), true, true).unwrap();
        assert_eq!(login.spec.args, vec!["-lc", "--", "-echo"]);
        assert!(login.spec.has_stdin);
        assert!(login.spec.merge_stderr);

        // Consecutive backslashes on Windows without login/BASH_ENV use single-bash env eval (no temp file)
        let clean_env = vec![("PATH".to_string(), r"C:\Windows\System32".to_string())];
        let backslashes = prepare_bash_spawn(
            bash,
            r"printf '%s' '\\server\share'",
            false,
            &cwd,
            clean_env.clone(),
            false,
            false,
        )
        .unwrap();
        assert!(
            backslashes.temp_script.is_none(),
            "short non-login double-backslash command should avoid temp script"
        );
        assert_eq!(backslashes.spec.args[0], "-c");
        assert_eq!(backslashes.spec.args[1], "--");
        assert!(backslashes.spec.args[2].contains("builtin eval"));
        assert!(backslashes.spec.args[2].contains(COMMAND_SOURCE_ENV));
        assert!(
            backslashes
                .spec
                .env
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case(COMMAND_SOURCE_ENV)
                    && v == r"printf '%s' '\\server\share'")
        );

        // Login mode or BASH_ENV with consecutive backslashes keeps `-p` loader isolation
        let login_backslashes = prepare_bash_spawn(
            bash,
            r"printf '%s' '\\server\share'",
            true,
            &cwd,
            clean_env.clone(),
            false,
            false,
        )
        .unwrap();
        let script = login_backslashes
            .temp_script
            .expect("login double-backslash command needs temp script");
        assert!(script.exists());
        assert_eq!(login_backslashes.spec.args[0], "-p");
        assert!(login_backslashes.spec.args[2].contains(r#"exec "$BASH" -lc -- "${1%.}""#));
        let content = std::fs::read_to_string(&script).unwrap();
        assert_eq!(content, r"printf '%s' '\\server\share'.");
        assert!(
            login_backslashes
                .spec
                .env
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(COMMAND_SCRIPT_ENV))
        );
        let _ = std::fs::remove_file(&script);

        let mut env_with_bash_env = clean_env.clone();
        env_with_bash_env.push(("BASH_ENV".to_string(), r"C:\tmp\env.sh".to_string()));
        let bash_env_prep = prepare_bash_spawn(
            bash,
            r"printf '%s' '\\server\share'",
            false,
            &cwd,
            env_with_bash_env,
            false,
            false,
        )
        .unwrap();
        let script = bash_env_prep
            .temp_script
            .expect("BASH_ENV double-backslash command needs temp script");
        assert_eq!(bash_env_prep.spec.args[0], "-p");
        assert!(bash_env_prep.spec.args[2].contains(r#"exec "$BASH" -c -- "${1%.}""#));
        let _ = std::fs::remove_file(&script);

        // Over MAX_ENV_COMMAND_BYTES without login/BASH_ENV uses single-bash temp script `builtin eval`
        let over_env = format!("echo {}", "b".repeat(MAX_ENV_COMMAND_BYTES + 64));
        let over_env_prep =
            prepare_bash_spawn(bash, &over_env, false, &cwd, clean_env, false, false).unwrap();
        let script = over_env_prep
            .temp_script
            .expect("over-env-cap command needs temp script");
        assert!(script.exists());
        assert_eq!(over_env_prep.spec.args[0], "-c");
        assert_eq!(over_env_prep.spec.args[1], "--");
        assert!(over_env_prep.spec.args[2].contains("builtin eval"));
        let _ = std::fs::remove_file(&script);

        // Over 1 MiB triggers top-level `builtin eval` even in login mode
        let huge = format!("echo {}", "a".repeat(MSYS_EXEC_ARGUMENT_BYTES + 16));
        let eval_prep =
            prepare_bash_spawn(bash, &huge, true, &cwd, Vec::new(), false, false).unwrap();
        let script = eval_prep
            .temp_script
            .expect("over-1MiB command needs script");
        assert!(script.exists());
        assert_eq!(eval_prep.spec.args[0], "-lc");
        assert_eq!(eval_prep.spec.args[1], "--");
        assert!(eval_prep.spec.args[2].contains("builtin eval"));
        let _ = std::fs::remove_file(&script);

        // Rejects interior NUL byte
        let nul_err = prepare_bash_spawn(bash, "echo\0bad", false, &cwd, Vec::new(), false, false);
        assert!(nul_err.is_err());
    }
}
