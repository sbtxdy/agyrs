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
        extra_env: Vec::new(),
        env,
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    }
}

fn expect_native(plan: Option<DirectSpawnPlan>) -> SpawnSpec {
    match plan.expect("expected native DirectSpawnPlan") {
        DirectSpawnPlan::Native(spec) => spec,
        DirectSpawnPlan::Batch { .. } => panic!("expected Native plan, got Batch"),
    }
}

fn expect_batch(plan: Option<DirectSpawnPlan>) -> (SpawnSpec, PathBuf) {
    match plan.expect("expected batch DirectSpawnPlan") {
        DirectSpawnPlan::Batch { spec, batch_path } => (spec, batch_path),
        DirectSpawnPlan::Native(_) => panic!("expected Batch plan, got Native"),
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
    let ok = expect_native(try_prepare_direct_spawn(&make_request(
        Runtime::Bash,
        r#"git status -sb "dir with spaces" 'literal$var'"#,
        env.clone(),
    )));
    assert_eq!(ok.executable, fake_git);
    assert_eq!(
        ok.args,
        vec!["status", "-sb", "dir with spaces", "literal$var"]
    );

    // Pwsh allows unquoted backslash arguments.
    let ok_pwsh = expect_native(try_prepare_direct_spawn(&make_request(
        Runtime::Pwsh,
        r"git status D:\agyrs\README.md",
        env.clone(),
    )));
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
    let pwsh_eq_quote = expect_native(try_prepare_direct_spawn(&make_request(
        Runtime::Pwsh,
        "git --msg=\"a b\"",
        env.clone(),
    )));
    assert_eq!(pwsh_eq_quote.args, vec!["--msg=a b"]);

    // Rejects login or BASH_ENV.
    let mut login_req = make_request(Runtime::Bash, "git status", env.clone());
    login_req.login = true;
    assert!(try_prepare_direct_spawn(&login_req).is_none());

    let mut env_bash_env = env;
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
    let spec = expect_native(try_prepare_direct_spawn(&make_request(
        Runtime::Pwsh,
        "mytool -Dfoo.bar=1 -I. -mhttp.server",
        env,
    )));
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

#[test]
fn accepts_safe_batch_shims_and_falls_back_on_hazards() {
    let dir = std::env::temp_dir().join(format!("agyrs-direct-batch-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("mkdir");
    let shim_cmd = dir.join("shim.cmd");
    let tool_bat = dir.join("tool.bat");
    fs::write(&shim_cmd, b"@echo off\r\n").expect("write shim.cmd");
    fs::write(&tool_bat, b"@echo off\r\n").expect("write tool.bat");

    let mut base_env = vec![("PATH".to_string(), dir.to_string_lossy().into_owned())];
    if let Ok(sr) = std::env::var("SystemRoot") {
        base_env.push(("SystemRoot".to_string(), sr));
    }
    if let Ok(comspec) = std::env::var("COMSPEC") {
        base_env.push(("COMSPEC".to_string(), comspec));
    }

    // Pwsh accepts bare `shim` and explicit `shim.cmd` with literal metacharacters & trailing `\`.
    let (pwsh_bare_spec, pwsh_bare_batch) = expect_batch(try_prepare_direct_spawn(&make_request(
        Runtime::Pwsh,
        r"shim '&' '|' '%PATH%' '^' 'C:\dir with space\'",
        base_env.clone(),
    )));
    assert_eq!(pwsh_bare_batch, shim_cmd);
    assert!(
        pwsh_bare_spec
            .executable
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("cmd.exe"))
    );
    assert_eq!(
        pwsh_bare_spec.args,
        vec!["&", "|", "%PATH%", "^", r"C:\dir with space\"]
    );

    let (_, pwsh_ext_batch) = expect_batch(try_prepare_direct_spawn(&make_request(
        Runtime::Pwsh,
        "shim.cmd ok",
        base_env.clone(),
    )));
    assert_eq!(pwsh_ext_batch, shim_cmd);

    // Bash accepts explicit `shim.cmd` and `tool.bat` without MSYS path hazard.
    let (bash_cmd_spec, bash_cmd_batch) = expect_batch(try_prepare_direct_spawn(&make_request(
        Runtime::Bash,
        r"shim.cmd '&' '|' '%PATH%' '^' 'C:\dir with space\'",
        base_env.clone(),
    )));
    assert_eq!(bash_cmd_batch, shim_cmd);
    assert_eq!(
        bash_cmd_spec.args,
        vec!["&", "|", "%PATH%", "^", r"C:\dir with space\"]
    );
    let (_, bash_bat_batch) = expect_batch(try_prepare_direct_spawn(&make_request(
        Runtime::Bash,
        "tool.bat plain",
        base_env.clone(),
    )));
    assert_eq!(bash_bat_batch, tool_bat);

    // Bash rejects bare `shim` (no explicit .cmd/.bat ext).
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Bash, "shim plain", base_env.clone()))
            .is_none()
    );

    // Bash rejects MSYS path hazard `/tmp/x` on `shim.cmd` unless MSYS_NO_PATHCONV=1.
    assert!(
        try_prepare_direct_spawn(&make_request(
            Runtime::Bash,
            "shim.cmd /tmp/x",
            base_env.clone(),
        ))
        .is_none()
    );

    // Double quotes inside arg -> silent fallback to None.
    assert!(
        try_prepare_direct_spawn(&make_request(
            Runtime::Pwsh,
            r#"shim 'say "hi"'"#,
            base_env.clone(),
        ))
        .is_none()
    );
    assert!(
        try_prepare_direct_spawn(&make_request(
            Runtime::Bash,
            r#"shim.cmd 'say "hi"'"#,
            base_env.clone(),
        ))
        .is_none()
    );

    // Newlines -> silent fallback to None.
    for cmd in ["shim\necho hi", "shim 'a\nb'", "shim.cmd 'a\rb'"] {
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Pwsh, cmd, base_env.clone())).is_none(),
            "unexpectedly direct-spawned newline: {cmd:?}"
        );
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Bash, cmd, base_env.clone())).is_none(),
            "unexpectedly direct-spawned newline in bash: {cmd:?}"
        );
    }

    // > 8,191 UTF-16 code units (both raw command length and expanded `%%cd:~,%` batch line) -> None.
    let huge_raw = format!("shim {}", "a".repeat(8_200));
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Pwsh, &huge_raw, base_env.clone()))
            .is_none()
    );
    let expanded_over_8191 = format!("shim '{}'", "%".repeat(1_200));
    assert!(
        try_prepare_direct_spawn(&make_request(
            Runtime::Pwsh,
            &expanded_over_8191,
            base_env.clone(),
        ))
        .is_none()
    );
    let expanded_over_8191_bash = format!("shim.cmd '{}'", "%".repeat(1_200));
    assert!(
        try_prepare_direct_spawn(&make_request(
            Runtime::Bash,
            &expanded_over_8191_bash,
            base_env.clone(),
        ))
        .is_none()
    );

    // `CD` env override combined with `%` arg -> silent fallback; plain arg without `%` stays direct.
    let mut cd_env = base_env.clone();
    cd_env.push(("CD".to_string(), r"C:\override".to_string()));
    assert!(
        try_prepare_direct_spawn(&make_request(
            Runtime::Pwsh,
            "shim '%PATH%'",
            cd_env.clone()
        ))
        .is_none()
    );
    assert!(
        try_prepare_direct_spawn(&make_request(
            Runtime::Bash,
            "shim.cmd '%PATH%'",
            cd_env.clone(),
        ))
        .is_none()
    );
    assert!(try_prepare_direct_spawn(&make_request(Runtime::Pwsh, "shim plain", cd_env)).is_some());

    // Missing/non-existent or non-cmd.exe COMSPEC falls back cleanly to None.
    let mut bad_comspec_env = base_env.clone();
    bad_comspec_env.push(("COMSPEC".to_string(), r"C:\nonexistent\cmd.exe".to_string()));
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Pwsh, "shim ok", bad_comspec_env))
            .is_none()
    );

    let fake_comspec = dir.join("not-cmd.exe");
    fs::write(&fake_comspec, b"").expect("create fake non-cmd COMSPEC");
    let mut non_cmd_comspec_env = base_env.clone();
    non_cmd_comspec_env.push((
        "COMSPEC".to_string(),
        fake_comspec.to_string_lossy().into_owned(),
    ));
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Pwsh, "shim ok", non_cmd_comspec_env))
            .is_none()
    );

    // UNC or >=248 UTF-16 code unit cwd falls back cleanly so cmd.exe never defaults to C:\Windows.
    for bad_cwd in [
        PathBuf::from(r"\\server\share\repo"),
        PathBuf::from("//server/share/repo"),
        PathBuf::from(format!(r"C:\{}", "a".repeat(250))),
    ] {
        let mut unc_req = make_request(Runtime::Pwsh, "shim ok", base_env.clone());
        unc_req.cwd = bad_cwd;
        assert!(
            try_prepare_direct_spawn(&unc_req).is_none(),
            "batch direct spawn must fall back for cwd {:?}",
            unc_req.cwd
        );
    }

    // Control chars (\x0B, \x0C, \x1A) must fall back cleanly.
    for ctrl_cmd in ["shim 'a\x0Bb'", "shim 'a\x0Cb'", "shim 'a\x1Ab'"] {
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Pwsh, ctrl_cmd, base_env.clone()))
                .is_none(),
            "batch direct spawn must fall back for {ctrl_cmd:?}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn native_batch_uses_literal_argv_and_rejects_unsafe_or_changed_targets() {
    use crate::env::{build_child_env_from, windows_root};
    use crate::exec::{FailureHintSettings, diagnose_handle_failure_hint, launch_with_interpreter};
    use agyrs_core::limits::HostKind;

    let dir = std::env::temp_dir().join(format!("agyrs native {}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let env = build_child_env_from(
        &[
            (
                "SystemRoot".into(),
                windows_root().to_string_lossy().into_owned(),
            ),
            ("AGYRS_SHELL_SCRUB_ENV".into(), "1".into()),
            ("EXAMPLE_TOKEN".into(), "synthetic".into()),
        ],
        None,
        None,
        false,
    );
    let hints = FailureHintSettings::new(HostKind::Codex, &env);
    for shim in ["demo.cmd", "demo.bat"] {
        let mut req = make_request(Runtime::Native, shim, env.vars.clone());
        req.cwd = dir.clone();
        req.executable = dir.join(shim);
        fs::write(&req.executable, b"@echo %1\r\n@echo %2\r\n@exit /b 7\r\n").unwrap();
        let target = fs::canonicalize(&req.executable).unwrap();
        let args = vec!["two words".into(), "left&right".into()];
        let process =
            launch_with_interpreter(req.clone(), false, Some((args, target.clone())), hints)
                .await
                .unwrap();
        let snapshot = process.wait_settled().await;
        assert_eq!(snapshot.exit_code, 7);
        let out = String::from_utf8(process.stdout().memory_head()).unwrap();
        assert_eq!(
            out.lines().collect::<Vec<_>>(),
            ["\"two words\"", "\"left&right\""]
        );
        let hint = diagnose_handle_failure_hint(&process, 7, shim, 1024, None).unwrap();
        assert!(hint.contains("scrubbed_env_count=1"));
        assert!(!hint.contains("EXAMPLE_TOKEN") && !hint.contains("synthetic"));

        let mismatch = Some((Vec::new(), dir.join("changed.cmd")));
        let error = launch_with_interpreter(req.clone(), false, mismatch, hints)
            .await
            .unwrap_err();
        assert!(error.message.contains("target changed"));
        req.extra_env.push(("CD".into(), r"C:\override".into()));
        for arg in ["%EXAMPLE%", "bad\"arg", "bad\narg"] {
            let invocation = Some((vec![arg.into()], target.clone()));
            let error = launch_with_interpreter(req.clone(), false, invocation, hints)
                .await
                .unwrap_err();
            assert!(error.message.contains("Cannot safely launch"));
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn real_host_batch_shim_executes_with_literal_metacharacters_and_spaces() {
    use crate::env::{build_child_env, detect_bash, detect_pwsh};
    use crate::exec::runner::launch;
    use crate::jobs::AuditTarget;
    use crate::session::{
        ExecuteRequest, ExecutionService, ExecutionServiceConfig, StaticWorkspaceProvider,
    };
    use tokio_util::sync::CancellationToken;

    let expected = "CMD:&;|;%PATH%;!PATH!;^;C:\\dir with space\\\\\nARGV:&;|;%PATH%;!PATH!;^;C:\\dir with space\\";
    let pwsh_cmd = r"shim '&' '|' '%PATH%' '!PATH!' '^' 'C:\dir with space\'";
    let bash_cmd = r"shim.cmd '&' '|' '%PATH%' '!PATH!' '^' 'C:\dir with space\'";

    if let Some(dir_os) = std::env::var_os("AGYRS_TEST_EXEC_SVC_SHIM_DIR") {
        let dir = PathBuf::from(dir_os);
        let svc = ExecutionService::with_config(ExecutionServiceConfig {
            workspace: std::sync::Arc::new(StaticWorkspaceProvider::new(dir.clone())),
            audit_target: AuditTarget::Disabled,
            ..ExecutionServiceConfig::default()
        });

        if detect_pwsh(
            false,
            std::time::Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .is_ok()
        {
            let res = svc
                .execute(
                    ExecuteRequest {
                        command: pwsh_cmd.to_string(),
                        shell: Runtime::Pwsh,
                        cwd: Some(dir.to_string_lossy().into_owned()),
                        ..ExecuteRequest::default()
                    },
                    CancellationToken::new(),
                    None,
                    None,
                )
                .await
                .expect("ExecutionService pwsh batch shim");
            assert_eq!(res["exit_code"], 0, "pwsh failed: {res}");
            let out = res["stdout"]
                .as_str()
                .unwrap_or("")
                .replace("\r\n", "\n")
                .trim_end_matches('\n')
                .to_string();
            assert_eq!(out, expected, "pwsh stdout mismatch: {res}");
        } else {
            let _ = crate::shared::require_env_test(
                "real_host_batch_shim_executes_with_literal_metacharacters_and_spaces: pwsh unavailable",
            );
        }

        if detect_bash(
            false,
            std::time::Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .is_ok()
        {
            let res = svc
                .execute(
                    ExecuteRequest {
                        command: bash_cmd.to_string(),
                        shell: Runtime::Bash,
                        cwd: Some(dir.to_string_lossy().into_owned()),
                        ..ExecuteRequest::default()
                    },
                    CancellationToken::new(),
                    None,
                    None,
                )
                .await
                .expect("ExecutionService bash batch shim");
            assert_eq!(res["exit_code"], 0, "bash failed: {res}");
            let out = res["stdout"]
                .as_str()
                .unwrap_or("")
                .replace("\r\n", "\n")
                .trim_end_matches('\n')
                .to_string();
            assert_eq!(out, expected, "bash stdout mismatch: {res}");
        } else {
            let _ = crate::shared::require_env_test(
                "real_host_batch_shim_executes_with_literal_metacharacters_and_spaces: Git Bash unavailable",
            );
        }

        svc.close().await;
        return;
    }

    let dir = std::env::temp_dir().join(format!("agyrs-batch-e2e-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("mkdir");
    fs::write(
        dir.join("dump.ps1"),
        "[Console]::Out.WriteLine('ARGV:' + ($args -join ';'))\r\n",
    )
    .expect("write dump.ps1");
    let shim_body = concat!(
        "@echo off\r\n",
        "setlocal DisableDelayedExpansion\r\n",
        "set \"A1=%~1\"\r\n",
        "set \"A2=%~2\"\r\n",
        "set \"A3=%~3\"\r\n",
        "set \"A4=%~4\"\r\n",
        "set \"A5=%~5\"\r\n",
        "set \"A6=%~6\"\r\n",
        "setlocal EnableDelayedExpansion\r\n",
        "echo(CMD:!A1!;!A2!;!A3!;!A4!;!A5!;!A6!\r\n",
        "endlocal\r\n",
        "\"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -NoProfile -NonInteractive -File \"%~dp0dump.ps1\" %*\r\n",
    );
    fs::write(dir.join("shim.cmd"), shim_body).expect("write shim.cmd");

    // 1. Direct `launch` proof with bogus interpreter paths (proves bash.exe/pwsh.exe are bypassed).
    let mut env = build_child_env(None, None, false).vars;
    let mut saw_path = false;
    for (k, v) in &mut env {
        if k.eq_ignore_ascii_case("PATH") {
            *v = format!("{};{v}", dir.display());
            saw_path = true;
        }
    }
    if !saw_path {
        env.push(("PATH".to_string(), dir.to_string_lossy().into_owned()));
    }

    for (runtime, cmd) in [(Runtime::Pwsh, pwsh_cmd), (Runtime::Bash, bash_cmd)] {
        let mut req = make_request(runtime, cmd, env.clone());
        req.executable = PathBuf::from(r"C:\nonexistent\interpreter.exe");
        req.cwd = dir.clone();
        let handle = launch(req)
            .await
            .expect("direct batch launch must bypass interpreter");
        let snap = handle.wait_settled().await;
        assert_eq!(snap.exit_code, 0, "direct launch failed for {runtime:?}");
        let raw_out = String::from_utf8_lossy(&handle.stdout().memory_head()).into_owned();
        let out = raw_out
            .replace("\r\n", "\n")
            .trim_end_matches('\n')
            .to_string();
        assert_eq!(out, expected, "direct launch mismatch for {runtime:?}");
    }

    // 2. End-to-end real-host `ExecutionService` verification with temp dir prepended to child PATH.
    let current_exe = std::env::current_exe().expect("current_exe");
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let child_path = format!("{};{orig_path}", dir.display());
    let test_name = format!(
        "{}::real_host_batch_shim_executes_with_literal_metacharacters_and_spaces",
        module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, rest)| rest)
    );
    let output = std::process::Command::new(current_exe)
        .env("PATH", child_path)
        .env("AGYRS_TEST_EXEC_SVC_SHIM_DIR", &dir)
        .args(["--exact", &test_name, "--nocapture"])
        .output()
        .expect("spawn child test process for ExecutionService");

    let _ = fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "ExecutionService child test failed (status={}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
