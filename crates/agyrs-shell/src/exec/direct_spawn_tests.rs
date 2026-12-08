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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn parse_simple_command_never_panics_on_arbitrary_quotes_pipes_and_whitespace(
        input in r#"[a-zA-Z0-9 '"|&;$`\\\t\r\n一中😀]{0,128}"#
    ) {
        for runtime in [Runtime::Bash, Runtime::Pwsh, Runtime::Python] {
            let parsed = parse_simple_command(&input, runtime);
            if runtime == Runtime::Python {
                prop_assert!(parsed.is_none());
                continue;
            }
            if let Some((cmd, args)) = parsed {
                prop_assert!(!cmd.is_empty());
                for tok in std::iter::once(&cmd).chain(args.iter()) {
                    prop_assert!(
                        !tok.chars().any(|c| c.is_control() && c != ' ' && c != '\t'),
                        "parsed token contained unexpected control char: {:?}",
                        tok
                    );
                }
            }
        }
    }
}
