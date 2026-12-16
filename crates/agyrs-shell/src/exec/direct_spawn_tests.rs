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

    // Bash can truncate Windows exit 256 to success, && shares stdin, and an
    // early head exit can break the producer's pipe. Preserve the complete source.
    for runtime in [Runtime::Bash, Runtime::Pwsh] {
        for command in [
            "git --version && git status",
            "git ls-files | head -n 1",
            "git ls-files | tail -n 1",
            "git ls-files | rg Cargo",
            "rg -q first && rg second",
            "node -e 'process.exit(256)' && git --version",
        ] {
            let req = make_request(runtime, command, env.clone());
            assert!(
                try_prepare_direct_spawn(&req).is_none(),
                "{runtime:?}: {command}"
            );
        }
    }

    // Rejects metacharacters, newlines, expanded assignments, paths, and expansions.
    for bad in [
        "git status | head",
        "git status && echo ok",
        "git status > out.txt",
        "git log\necho hi",
        "FOO=$HOME git status",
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
fn bash_direct_spawn_applies_only_unquoted_prefix_assignments_to_the_child() {
    let dir = std::env::temp_dir().join(format!("agyrs-bash-prefix-{}", Uuid::new_v4()));
    fs::create_dir(&dir).expect("mkdir");
    fs::write(dir.join("git.exe"), b"MZ-test").expect("git");
    fs::write(dir.join("shim.cmd"), b"@echo off").expect("batch");
    let env = vec![
        ("PATH".into(), dir.to_string_lossy().into_owned()),
        ("FOO".into(), "base".into()),
        ("OUT_data".into(), "input".into()),
        ("MSYS_NO_PATHCONV".into(), "1".into()),
        (
            "COMSPEC".into(),
            crate::env::system_tool(&["cmd.exe"]).display().to_string(),
        ),
    ];
    expect_batch(try_prepare_direct_spawn(&make_request(
        Runtime::Bash,
        "shim.cmd ok",
        env.clone(),
    )));
    let req = make_request(Runtime::Bash, "FOO=1 git status", env.clone());
    let direct = expect_native(try_prepare_direct_spawn(&req));
    assert_eq!(direct.args, ["status"]);
    assert_eq!(env_value(&direct.env, "FOO"), Some("1"));
    assert_eq!(req.env, env);
    let cmd = " \tFOO=1 FOO=2\tGIT_OPTIONAL_LOCKS=0 LABEL=a=b BLANK= git status FOO=arg";
    let req = make_request(Runtime::Bash, cmd, env.clone());
    let direct = expect_native(try_prepare_direct_spawn(&req));
    assert_eq!(direct.executable, dir.join("git.exe"));
    assert_eq!(direct.args, ["status", "FOO=arg"]);
    assert_eq!(env_value(&direct.env, "FOO"), Some("2"));
    assert_eq!(env_value(&direct.env, "GIT_OPTIONAL_LOCKS"), Some("0"));
    assert_eq!(env_value(&direct.env, "LABEL"), Some("a=b"));
    assert_eq!(env_value(&direct.env, "BLANK"), Some(""));
    assert_eq!(env_value(&direct.env, "OUT_data"), Some("input"));
    assert_eq!(req.env, env);
    assert_eq!(req.command, cmd);
    assert!(bash_assignments("FOO=1 git status", &[]).is_none());
    assert!(try_prepare_direct_spawn(&make_request(Runtime::Pwsh, cmd, env.clone())).is_none());
    for prefix in [
        "9VAR=1",
        "BAD-NAME=x",
        "FOO+=x",
        "'FOO=1'",
        "FOO='a b'",
        "FOO=\"x\"",
        "FOO=x$y",
        "FOO=~",
        "FOO=/c/work",
        "FOO=one foo=two",
        "Foo=one",
        "PATH=tmp",
        "Path=tmp",
        "PATHEXT=.CMD",
        "bash_env=hook",
        "MSYS_NO_PATHCONV=0",
        "COMSPEC=cmd.exe",
        "CD=tmp",
        "ANTIGRAVITY_DEBUG=1",
        "AGYRS_SHELL_COMMAND_SOURCE=x",
        "GIT_CONFIG_COUNT=2",
        "GIT_EDITOR=editor",
        "SSH_ASKPASS=tool",
        "API_TOKEN=x",
        "OUT_data=other",
        "EUID=1",
    ] {
        let cmd = format!("{prefix} git status");
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Bash, &cmd, env.clone())).is_none(),
            "{cmd}"
        );
    }
    for cmd in [
        "FOO=1",
        "FOO=1 echo hi",
        "FOO=1 git status | cat",
        "FOO=1 shim.cmd ok",
    ] {
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Bash, cmd, env.clone())).is_none(),
            "{cmd}"
        );
    }
    for key in ["BASH_ENV", "BASH_FUNC_git%%", "SHELLOPTS", "BASHOPTS"] {
        let mut shadowed = env.clone();
        shadowed.push((key.into(), "hook".into()));
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Bash, cmd, shadowed)).is_none(),
            "{key}"
        );
    }
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn bash_direct_pwd_tracks_the_child_cwd_and_falls_back_for_mounts() {
    let system = crate::env::system32_dir();
    let exe = system.join("where.exe");
    let env = vec![
        ("PATH".into(), system.display().to_string()),
        ("PWD".into(), "/c/stale".into()),
        ("MSYS_NO_PATHCONV".into(), "1".into()),
    ];
    let mut req = make_request(Runtime::Bash, "", env.clone());
    req.executable = PathBuf::from(r"C:\Program Files\Git\usr\bin\bash.exe");
    req.cwd = PathBuf::from(r"d:\work tree\目录");
    for command in [
        "FLAG=1 where.exe where.exe".to_string(),
        format!(r#""{}" where.exe"#, exe.display()),
        r#"where.exe "D:\some path\file""#.to_string(),
    ] {
        req.command = command;
        let spec = expect_native(try_prepare_direct_spawn(&req));
        assert_eq!(env_value(&spec.env, "PWD"), Some("/d/work tree/目录"));
        assert_eq!(spec.env.iter().filter(|(key, _)| key == "PWD").count(), 1);
        assert_eq!(req.env, env);
    }
    req.cwd = PathBuf::from(r"D:\");
    let spec = expect_native(try_prepare_direct_spawn(&req));
    assert_eq!(env_value(&spec.env, "PWD"), Some("/d"));
    req.env.pop();
    let spec = expect_native(try_prepare_direct_spawn(&req));
    assert_eq!(env_value(&spec.env, "PWD"), Some("D:/"));
    req.cwd = PathBuf::from(r"D:\repo");
    req.env[1].1 = r"d:\REPO".into();
    let spec = expect_native(try_prepare_direct_spawn(&req));
    assert_eq!(env_value(&spec.env, "PWD"), Some(r"d:\REPO"));
    req.env[1].1 = "/d/repo".into();
    let spec = expect_native(try_prepare_direct_spawn(&req));
    assert_eq!(env_value(&spec.env, "PWD"), Some("D:/repo"));
    req.env.push(("MSYS2_ENV_CONV_EXCL".into(), "PWD".into()));
    assert!(try_prepare_direct_spawn(&req).is_none());
    req.env.pop();
    assert!(
        bash_direct_pwd(
            &req,
            Path::new(r"C:\Program Files\Git\usr\bin\printenv.exe")
        )
        .is_none()
    );
    req.env[1].0 = "pWd".into();
    assert!(try_prepare_direct_spawn(&req).is_none());
    req.env = env;
    req.env.push(("TEMP".into(), r"D:\Temp".into()));
    for cwd in [
        r"C:\Program Files\Git\usr",
        r"D:\temp\dir",
        r"\\server\share",
        r"\\?\D:\repo",
    ] {
        req.cwd = PathBuf::from(cwd);
        assert!(try_prepare_direct_spawn(&req).is_none(), "{cwd}");
    }
    req.cwd = PathBuf::from(r"D:\template");
    assert!(try_prepare_direct_spawn(&req).is_some());
    req.command = format!(r#""{}" where.exe"#, exe.display());
    req.env.clear();
    assert!(try_prepare_direct_spawn(&req).is_none());
}

#[tokio::test]
async fn bash_direct_pwd_matches_git_bash_for_a_native_child() {
    use crate::env::{build_child_env, detect_bash, detect_python};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let timeout = Duration::from_secs(5);
    let Ok(bash) = detect_bash(false, timeout, CancellationToken::new()).await else {
        let _ = crate::shared::require_env_test("bash_direct_pwd: Git Bash unavailable");
        return;
    };
    let Ok(python) = detect_python(false, timeout, CancellationToken::new()).await else {
        let _ = crate::shared::require_env_test("bash_direct_pwd: Python unavailable");
        return;
    };
    let command = r#"FLAG=1 python.exe -B -c 'import os;print(os.environ["PWD"])'"#;
    let mut env = build_child_env(Some(&bash), python.parent(), true).vars;
    env.retain(|(key, _)| {
        !matches!(
            key.to_ascii_uppercase().as_str(),
            "PWD"
                | "MSYS_NO_PATHCONV"
                | "MSYS2_ENV_CONV_EXCL"
                | "BASH_ENV"
                | "SHELLOPTS"
                | "BASHOPTS"
        )
    });
    env.push(("PWD".into(), "/s/stale".into()));
    let mut req = make_request(Runtime::Bash, command, env);
    req.executable = bash.path;
    req.cwd = crate::env::system32_dir();
    for disabled in [false, true] {
        if disabled {
            req.env.push(("MSYS_NO_PATHCONV".into(), "1".into()));
        }
        let native = std::process::Command::new(&req.executable)
            .args(["-c", "--", command])
            .env_clear()
            .envs(req.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&req.cwd)
            .output()
            .expect("Git Bash");
        assert!(native.status.success(), "{native:?}");
        let spec = expect_native(try_prepare_direct_spawn(&req));
        let expected = String::from_utf8(native.stdout).expect("native PWD");
        assert_eq!(env_value(&spec.env, "PWD"), Some(expected.trim_end()));
    }
}

#[tokio::test]
async fn bash_prefix_and_quoted_exe_reach_the_child_without_starting_bash() {
    let system = crate::env::system32_dir();
    let exe = system.join("where.exe");
    // where.exe looks up the variable itself. The placeholder shell cannot run.
    let command = format!(
        r#"DIRECT_DIR=. "{}" '$DIRECT_DIR:where.exe'"#,
        exe.display()
    );
    let env = vec![
        (
            "SystemRoot".into(),
            crate::env::windows_root().display().to_string(),
        ),
        ("DIRECT_DIR".into(), "missing".into()),
    ];
    let mut req = make_request(Runtime::Bash, &command, env);
    req.cwd = system;
    let handle = crate::exec::runner::launch(req)
        .await
        .expect("direct launch");
    assert_eq!(handle.wait_settled().await.exit_code, 0);
    let output = handle.stdout().memory_head();
    assert!(
        String::from_utf8_lossy(&output)
            .to_ascii_lowercase()
            .contains("where.exe")
    );
}

#[test]
fn bash_double_quoted_drive_paths_keep_literal_separators_and_reject_escapes() {
    let (_, args, quoted_path) = parse_simple_command(
        r#"git -C "D:\work tree\目录\new" --path="C:\Program Files\Git" status"#,
        Runtime::Bash,
    )
    .expect("literal paths");
    assert!(quoted_path);
    assert_eq!(
        args,
        [
            "-C",
            r"D:\work tree\目录\new",
            r"--path=C:\Program Files\Git",
            "status"
        ]
    );
    for command in [
        r#"git "D:\dir\""#,
        r#"git "C:\\two""#,
        r#"git "C:\$HOME""#,
        r#"git "C:\dir\"file""#,
        r#"git "C:\dir\!""#,
        r#"git "\\host\share""#,
        r#"git "x\n""#,
        r"git C:\one",
    ] {
        assert!(
            parse_simple_command(command, Runtime::Bash).is_none(),
            "{command}"
        );
    }
}

#[test]
fn bash_direct_spawn_accepts_a_fully_quoted_local_exe_but_leaves_other_paths_to_the_shell() {
    let dir = std::env::temp_dir().join(format!("agyrs quoted-{}", Uuid::new_v4()));
    fs::create_dir(&dir).expect("mkdir");
    let exe = dir.join("tool.exe");
    fs::write(&exe, b"MZ-test").expect("test executable");
    let command = format!(r#"KEY=VAL "{}" "C:\work tree\one""#, exe.display());
    let env = vec![("PATH".into(), dir.display().to_string())];
    let direct = expect_native(try_prepare_direct_spawn(&make_request(
        Runtime::Bash,
        &command,
        env.clone(),
    )));
    assert_eq!(direct.executable, exe);
    assert_eq!(direct.args, [r"C:\work tree\one"]);
    assert_eq!(env_value(&direct.env, "KEY"), Some("VAL"));
    for name in ["cmd.exe", "tool.cmd", "tool.bat", "tool.com", "tool.ps1"] {
        let path = dir.join(name);
        fs::write(&path, b"MZ-test").expect("unsupported file");
        let command = format!(r#""{}" arg"#, path.display());
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Bash, &command, env.clone())).is_none(),
            "{name}"
        );
    }
    let command = format!(r#""{}" arg"#, exe.display());
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Pwsh, &command, env.clone())).is_none()
    );
    fs::write(&exe, b"#!/bin/sh").expect("non-native file");
    assert!(try_prepare_direct_spawn(&make_request(Runtime::Bash, &command, env)).is_none());
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn pwsh_prefers_the_resolved_git_install_only_and_preserves_wrapper_path_order() {
    let root = DirectGit::test_install();
    let cmd = root.join("cmd");
    let original = format!(r"{};C:\original", cmd.display());
    let env = vec![
        ("Path".into(), original.clone()),
        ("home".into(), r"C:\Users\Person".into()),
        ("OUT_upstream".into(), "data".into()),
    ];
    let req = make_request(Runtime::Pwsh, "git status -sb", env.clone());
    let direct = expect_native(try_prepare_direct_spawn(&req));
    assert_eq!(direct.executable, root.join(r"ucrt64\bin\git.exe"));
    assert_eq!(direct.args, ["status", "-sb"]);
    let path = format!(
        r"{0}\ucrt64\bin;{0}\usr\bin;C:\Users\Person\bin;{original}",
        root.display()
    );
    assert_eq!(env_value(&direct.env, "PATH"), Some(path.as_str()));
    assert_eq!(env_value(&direct.env, "MSYSTEM"), Some("UCRT64"));
    assert_eq!(env_value(&direct.env, "PLINK_PROTOCOL"), Some("ssh"));
    assert_eq!(env_value(&direct.env, "OUT_upstream"), Some("data"));
    assert_eq!(req.env, env);
    for (runtime, command) in [(Runtime::Bash, "git status"), (Runtime::Pwsh, "git gui")] {
        let spec = expect_native(try_prepare_direct_spawn(&make_request(
            runtime,
            command,
            env.clone(),
        )));
        assert_eq!(spec.executable, cmd.join("git.exe"));
        assert_eq!(spec.env, env);
    }
    let first = root.join("shim");
    fs::create_dir(&first).expect("earlier PATH directory");
    fs::write(first.join("git.exe"), b"custom").expect("custom Git");
    let mut shadowed = env.clone();
    let scripts = root.join("scripts");
    shadowed[0].1 = format!("{};{};{original}", scripts.display(), first.display());
    let spec = expect_native(try_prepare_direct_spawn(&make_request(
        Runtime::Pwsh,
        "git status",
        shadowed.clone(),
    )));
    assert_eq!(spec.executable, first.join("git.exe"));
    assert_eq!(spec.env, shadowed);
    // The missing directory becoming present invalidates the warm hit even on coarse clocks.
    fs::create_dir(&scripts).expect("create scripts");
    fs::write(scripts.join("git.ps1"), b"# script").expect("shadow");
    assert!(
        try_prepare_direct_spawn(&make_request(Runtime::Pwsh, "git --version", shadowed)).is_none()
    );
    fs::remove_file(root.join(r"ucrt64\bin\git.exe")).expect("remove the preferred target");
    let fallback = expect_native(try_prepare_direct_spawn(&req));
    assert_eq!(fallback.executable, cmd.join("git.exe"));
    assert_eq!(fallback.env, env);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn pwsh_direct_spawn_respects_unicode_separators_and_executable_shadowing() {
    let dir = std::env::temp_dir().join(format!("agyrs-pwsh-tools-{}", Uuid::new_v4()));
    fs::create_dir(&dir).expect("mkdir");
    let shadow = dir.join("shadow");
    fs::create_dir(&shadow).expect("shadow directory");
    let env = vec![("Path".into(), dir.to_string_lossy().into_owned())];
    let shadow_env = vec![(
        "PATH".into(),
        format!("{};{}", shadow.display(), dir.display()),
    )];
    for tool in ["curl", "wget"] {
        let exe = dir.join(format!("{tool}.exe"));
        fs::write(&exe, b"MZ-test").expect("tool");
        fs::write(shadow.join(format!("{tool}.ps1")), b"# script").expect("shadow");
        let command = format!("{tool} --version");
        let direct = expect_native(try_prepare_direct_spawn(&make_request(
            Runtime::Pwsh,
            &command,
            env.clone(),
        )));
        assert_eq!(direct.executable, exe);
        assert_eq!(direct.args, ["--version"]);
        for arg in ["'O’’Neil'", "'it’s'", r#""left“”right""#, r#""low„quote""#] {
            let command = format!("{tool} -H {arg} --version");
            assert!(
                try_prepare_direct_spawn(&make_request(Runtime::Pwsh, &command, env.clone(),))
                    .is_none(),
                "{command}"
            );
            let (_, args, _) = parse_simple_command(&command, Runtime::Bash).expect("Bash literal");
            assert_eq!(args[1], &arg[1..arg.len() - 1]);
        }
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Pwsh, &command, shadow_env.clone()))
                .is_none()
        );
    }
    for space in ['\u{a0}', '\u{2003}', '\u{202f}', '\u{3000}'] {
        let word = format!("left{space}right");
        let unquoted = format!("curl -o {word}");
        assert!(
            try_prepare_direct_spawn(&make_request(Runtime::Pwsh, &unquoted, env.clone()))
                .is_none()
        );
        let quoted = format!("curl '{word}' \"{word}\"");
        let direct = expect_native(try_prepare_direct_spawn(&make_request(
            Runtime::Pwsh,
            &quoted,
            env.clone(),
        )));
        assert_eq!(direct.args, [word.as_str(), word.as_str()]);
        assert_eq!(
            parse_simple_command(&unquoted, Runtime::Bash),
            Some(("curl".into(), vec!["-o".into(), word], false))
        );
    }
    fs::remove_dir_all(dir).expect("cleanup");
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
            Some((cmd, expected_args, false)),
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
    let native = make_request(Runtime::Native, "shim.cmd", Vec::new());
    assert!(prepare_batch_shim_plan(&native, shim_cmd, Vec::new()).is_none());
    let mut missing_comspec = base_env.clone();
    missing_comspec.retain(|(key, _)| !key.eq_ignore_ascii_case("COMSPEC"));
    for runtime in [Runtime::Pwsh, Runtime::Bash] {
        let req = make_request(runtime, "shim.cmd plain", missing_comspec.clone());
        assert!(try_prepare_direct_spawn(&req).is_none());
    }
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
