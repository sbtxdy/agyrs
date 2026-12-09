use super::*;
use crate::exec::inputs::ExecOptions;
use crate::shared::tools::ReachableExits;
use proptest::prelude::*;
use std::fs;
use std::path::PathBuf;
use uuid::Uuid;

fn make_request(runtime: Runtime, command: &str, env: Vec<(String, String)>) -> LaunchRequest {
    LaunchRequest {
        runtime,
        executable: PathBuf::from("placeholder.exe"),
        command: command.to_string(),
        cwd: std::env::temp_dir(),
        wsl_context: None,
        extra_env: Vec::new(),
        env,
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        session_id: None,
        session_close: None,
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    }
}

#[test]
fn tokenizes_literal_commands_and_rejects_shell_syntax_or_builtins() {
    let dir = std::env::temp_dir().join(format!("agyrs-direct-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("mkdir");
    let fake_git = dir.join("git.exe");
    let fake_echo = dir.join("echo.exe");
    fs::write(&fake_git, b"MZ-test").expect("write fake git.exe");
    fs::write(&fake_echo, b"MZ-test").expect("write fake echo.exe");
    let env = vec![
        ("PATH".to_string(), dir.to_string_lossy().into_owned()),
        ("MSYS_NO_PATHCONV".to_string(), "1".to_string()),
    ];

    // Simple literal Bash command succeeds.
    let ok = try_prepare_direct_spawn(&make_request(
        Runtime::Bash,
        r#"git status -sb "dir with spaces" 'literal$var'"#,
        env.clone(),
    ))
    .expect("simple git command must direct spawn");
    assert_eq!(ok.executable, fake_git);
    assert_eq!(
        ok.args,
        vec!["status", "-sb", "dir with spaces", "literal$var"]
    );

    // Pwsh allows unquoted backslash arguments.
    let ok_pwsh = try_prepare_direct_spawn(&make_request(
        Runtime::Pwsh,
        r"git status D:\agyrs\README.md",
        env.clone(),
    ))
    .expect("pwsh literal path must direct spawn");
    assert_eq!(ok_pwsh.args, vec!["status", r"D:\agyrs\README.md"]);

    // Rejects Bash builtins even when echo.exe exists on PATH.
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Bash, "echo hi", env.clone())).is_none()
    );
    assert!(try_prepare_direct_spawn(&make_request(Runtime::Bash, "pwd", env.clone())).is_none());

    // Rejects Pwsh aliases & Verb-Noun cmdlets.
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Pwsh, "ls -la", env.clone())).is_none()
    );
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Pwsh, "Get-ChildItem", env.clone()))
            .is_none()
    );

    // Rejects metacharacters, newlines, env assignments, paths, quotes-inside-expansions, login, BASH_ENV.
    for bad in [
        "git status | head",
        "git status && echo ok",
        "git status > out.txt",
        "git log\necho hi",
        "FOO=1 git status",
        "./git status",
        r#"git commit -m "$MSG""#,
        r#"git commit -m "a\nb""#,
        "git status *.rs",
        "git 'unclosed",
    ] {
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Bash, bad, env.clone())).is_none(),
            "Bash unexpectedly direct-spawned: {bad}"
        );
    }

    for bad_pwsh in [
        "git a,b",
        "git @args",
        "git %x",
        "git `\"hi`\"",
        "git \"a\"\"b\"",
        "git 'a''b'",
        "git \"a\"b",
        "git 'a'\"b\"",
        "\"git\" --version",
        "git -p:foo=bar",
        "fc file1 file2",
        "git “smart”",
    ] {
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Pwsh, bad_pwsh, env.clone())).is_none(),
            "Pwsh unexpectedly direct-spawned: {bad_pwsh}"
        );
    }
    // `--flag="a b"` keeps unquoted prefix + quoted suffix cleanly in Pwsh.
    let pwsh_eq_quote = try_prepare_direct_spawn(&make_request(
        Runtime::Pwsh,
        "git --msg=\"a b\"",
        env.clone(),
    ))
    .expect("pwsh --flag=\"a b\" stays one token");
    assert_eq!(pwsh_eq_quote.args, vec!["--msg=a b"]);

    // Rejects login or BASH_ENV.
    let mut login_req = make_request(Runtime::Bash, "git status", env.clone());
    login_req.login = true;
    assert!(try_prepare_direct_spawn(&login_req).is_none());

    let mut env_bash_env = env.clone();
    env_bash_env.push(("BASH_ENV".to_string(), r"C:\tmp\rc.sh".to_string()));
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Bash, "git status", env_bash_env))
            .is_none()
    );

    // Rejects POSIX path-conversion triggers in Bash when path conversion is enabled.
    let env_pathconv = vec![("PATH".to_string(), dir.to_string_lossy().into_owned())];
    for hazard in [
        "git log /foo/bar",
        "git --git-dir=/c/repo/.git status",
        "git -I/usr/include status",
    ] {
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Bash, hazard, env_pathconv.clone()))
                .is_none(),
            "Bash unexpectedly bypassed pathconv for: {hazard}"
        );
    }
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Bash, "git status", env_pathconv))
            .is_some()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pwsh_rejects_hyphenless_builtins_aliases_and_get_verb_cmdlets_even_with_matching_exe() {
    let dir = std::env::temp_dir().join(format!("agyrs-direct-pwsh-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("mkdir");
    for exe_name in [
        "help.exe",
        "mkdir.exe",
        "pause.exe",
        "prompt.exe",
        "oss.exe",
        "tabexpansion2.exe",
        "gcb.exe",
        "scb.exe",
        "tnc.exe",
        "configuration.exe",
        "psconsolehostreadline.exe",
        "safegetcommand.exe",
        "convert-foo.exe",
        "backup-item.exe",
        "optimize-volume.exe",
        "watch-dir.exe",
    ] {
        fs::write(dir.join(exe_name), b"MZ-test").expect("write fake exe");
    }
    let env = vec![("PATH".to_string(), dir.to_string_lossy().into_owned())];

    for cmd in [
        "help ls",
        "mkdir foo",
        "gcb",
        "scb hello",
        "tnc localhost",
        "pause",
        "prompt",
        "oss",
        "tabexpansion2",
        "cd..",
        r"cd\",
        "cd~",
        "configuration",
        "psconsolehostreadline",
        "safegetcommand",
        "convert-foo",
        "Convert-Foo -Bar baz",
        "backup-item",
        "optimize-volume",
        "watch-dir",
    ] {
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Pwsh, cmd, env.clone())).is_none(),
            "Pwsh unexpectedly direct-spawned builtin/alias/cmdlet: {cmd}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn direct_spawn_pwsh_preserves_single_dash_dot_arguments() {
    let dir = std::env::temp_dir().join(format!("agyrs-direct-pwsh-dot-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("mkdir");
    let fake_tool = dir.join("mytool.exe");
    fs::write(&fake_tool, b"MZ-test").expect("write fake mytool.exe");
    let env = vec![("PATH".to_string(), dir.to_string_lossy().into_owned())];

    // Per specs/NON_GOALS.md, direct_spawn must never auto-rewrite user command text;
    // single-dash dotted flags/modules stay intact as single literal argv tokens.
    let spec = try_prepare_direct_spawn(&make_request(
        Runtime::Pwsh,
        "mytool -Dfoo.bar=1 -I. -mhttp.server",
        env,
    ))
    .expect("pwsh single-dash dotted arguments must direct spawn");
    assert_eq!(spec.executable, fake_tool);
    assert_eq!(spec.args, vec!["-Dfoo.bar=1", "-I.", "-mhttp.server"]);

    let _ = fs::remove_dir_all(&dir);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn parse_simple_command_roundtrips_exact_literal_argv(
        cmd in "[a-z][a-z0-9_-]{0,10}",
        args in prop::collection::vec(
            (
                "[a-zA-Z0-9_./=:-]{1,12}",
                0u8..3u8,
            ),
            0..6,
        ),
        runtime in prop::sample::select(&[Runtime::Bash, Runtime::Pwsh][..]),
    ) {
        let mut parts = vec![cmd.clone()];
        let mut expected_args = Vec::with_capacity(args.len());
        for (raw, quote_kind) in args {
            let formatted = match quote_kind {
                1 => format!("'{raw}'"),
                2 => format!("\"{raw}\""),
                _ => {
                    if runtime == Runtime::Pwsh && raw.starts_with('-') && raw.contains(':') {
                        format!("\"{raw}\"")
                    } else {
                        raw.clone()
                    }
                }
            };
            parts.push(formatted);
            expected_args.push(raw);
        }
        let command_line = parts.join(" ");
        prop_assert_eq!(
            parse_simple_command(&command_line, runtime),
            Some((cmd, expected_args)),
            "failed roundtrip for {:?}: {:?}",
            runtime,
            command_line
        );
    }

    #[test]
    fn parse_simple_command_rejects_metacharacters_and_unclosed_quotes(
        cmd in "[a-z]{1,8}",
        arg in "[a-z0-9]{1,8}",
        hazard in prop::sample::select(&[
            "|", "&", ";", "<", ">", "(", ")", "$x", "`x", "\n", "'unclosed", "\"unclosed",
        ][..]),
        runtime in prop::sample::select(&[Runtime::Bash, Runtime::Pwsh, Runtime::Python][..]),
    ) {
        let command_line = format!("{cmd} {arg} {hazard}");
        prop_assert!(
            parse_simple_command(&command_line, runtime).is_none(),
            "unexpectedly accepted metacharacter/unclosed quote for {:?}: {:?}",
            runtime,
            command_line
        );
    }

    #[test]
    fn bash_msys_path_hazard_blocks_at_and_plus_prefix_slash_args(
        prefix in prop::sample::select(&["@", "+"][..]),
        seg in "[a-zA-Z0-9_-]{1,10}",
        rest in "[a-zA-Z0-9_./-]{0,12}",
    ) {
        let dir = std::env::temp_dir().join(format!("agyrs-direct-prop-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("git.exe"), b"MZ-test").expect("write fake git.exe");
        let env_pathconv = vec![("PATH".to_string(), dir.to_string_lossy().into_owned())];
        let arg = format!("{prefix}/{seg}/{rest}");
        let cmd = format!("git status {arg}");
        prop_assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Bash, &cmd, env_pathconv)).is_none(),
            "Bash pathconv hazard was not blocked for arg: {arg}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn direct_spawn_excludes_cmd_exe_and_flags_msys_at_and_plus_pathconv() {
    use crate::env::{detect_bash, detect_pwsh};
    use crate::jobs::AuditTarget;
    use crate::session::{
        ExecuteRequest, ExecutionService, ExecutionServiceConfig, StaticWorkspaceProvider,
    };
    use tokio_util::sync::CancellationToken;

    let dir = std::env::temp_dir().join(format!("agyrs-direct-cmd-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("mkdir");
    fs::write(dir.join("cmd.exe"), b"MZ-test").expect("write fake cmd.exe");
    fs::write(dir.join("git.exe"), b"MZ-test").expect("write fake git.exe");

    let env_no_pc = vec![
        ("PATH".to_string(), dir.to_string_lossy().into_owned()),
        ("MSYS_NO_PATHCONV".to_string(), "1".to_string()),
    ];
    for runtime in [Runtime::Bash, Runtime::Pwsh] {
        for cmd in ["cmd /c echo hi", "CMD.EXE /c echo hi", "Cmd /c dir"] {
            assert!(
                try_prepare_direct_spawn(&make_request(runtime, cmd, env_no_pc.clone())).is_none(),
                "{runtime:?} must not direct-spawn cmd.exe: {cmd}"
            );
        }
    }

    let env_pc = vec![("PATH".to_string(), dir.to_string_lossy().into_owned())];
    for hazard in ["git @/tmp/args.rsp", "git +/c/foo/bar", "git foo+/bar"] {
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Bash, hazard, env_pc.clone()))
                .is_none(),
            "Bash must flag @/ and +/ MSYS pathconv hazard: {hazard}"
        );
    }

    // Real-host differential check: compare ExecutionService output against native pwsh/bash.
    let svc = ExecutionService::with_config(ExecutionServiceConfig {
        workspace: std::sync::Arc::new(StaticWorkspaceProvider::new(dir.clone())),
        audit_target: AuditTarget::Disabled,
        ..ExecutionServiceConfig::default()
    });
    if let Ok(pwsh) = detect_pwsh(
        false,
        std::time::Duration::from_secs(10),
        CancellationToken::new(),
    )
    .await
    {
        for cmd in [
            r#"cmd /c 'if exist "C:\Windows" echo YES'"#,
            r#"cmd /c 'echo "hello world"'"#,
        ] {
            let native = std::process::Command::new(&pwsh)
                .args(["-NoProfile", "-NonInteractive", "-Command", cmd])
                .output()
                .expect("native pwsh");
            assert!(native.status.success(), "native pwsh failed for {cmd}");
            let expected = String::from_utf8_lossy(&native.stdout).trim().to_string();

            let res = svc
                .execute(
                    ExecuteRequest {
                        command: cmd.to_string(),
                        shell: Runtime::Pwsh,
                        cwd: Some(dir.to_string_lossy().into_owned()),
                        ..ExecuteRequest::default()
                    },
                    CancellationToken::new(),
                    None,
                    None,
                )
                .await
                .expect("execute pwsh");
            assert_eq!(res["exit_code"], 0, "svc pwsh failed for {cmd}: {res}");
            assert_eq!(
                res["stdout"].as_str().unwrap_or("").trim(),
                expected,
                "pwsh differential mismatch for {cmd}"
            );
        }
    } else {
        let _ = crate::shared::require_env_test(
            "direct_spawn_excludes_cmd_exe_and_flags_msys_at_and_plus_pathconv: pwsh unavailable",
        );
    }

    if let Ok(bash) = detect_bash(
        false,
        std::time::Duration::from_secs(10),
        CancellationToken::new(),
    )
    .await
    {
        for cmd in [r#"cmd /c echo "a@b""#, r#"cmd /c 'echo "hello world"'"#] {
            let native = std::process::Command::new(&bash.path)
                .env("MSYS_NO_PATHCONV", "1")
                .args(["-c", cmd])
                .output()
                .expect("native bash");
            assert!(native.status.success(), "native bash failed for {cmd}");
            let expected = String::from_utf8_lossy(&native.stdout).trim().to_string();

            let res = svc
                .execute(
                    ExecuteRequest {
                        command: cmd.to_string(),
                        shell: Runtime::Bash,
                        cwd: Some(dir.to_string_lossy().into_owned()),
                        ..ExecuteRequest::default()
                    },
                    CancellationToken::new(),
                    None,
                    None,
                )
                .await
                .expect("execute bash");
            assert_eq!(res["exit_code"], 0, "svc bash failed for {cmd}: {res}");
            assert_eq!(
                res["stdout"].as_str().unwrap_or("").trim(),
                expected,
                "bash differential mismatch for {cmd}"
            );
        }
    } else {
        let _ = crate::shared::require_env_test(
            "direct_spawn_excludes_cmd_exe_and_flags_msys_at_and_plus_pathconv: Git Bash unavailable",
        );
    }

    svc.close().await;
    let _ = fs::remove_dir_all(&dir);
}
