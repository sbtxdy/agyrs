use super::*;
use crate::env::{build_child_env, detect_bash, merge_extra_env_case_insensitive};
use crate::exec::{ExecOptions, LaunchRequest, launch};
use crate::shared::tools::ReachableExits;
use std::fs;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[test]
fn accepts_only_supported_guards_literal_producers_and_line_counts() {
    for (command, input) in [
        (
            "cat -- './file name'|tail -n 2",
            Input::Cat("./file name".into()),
        ),
        ("echo 'a b' c|head", Input::Literal(b"a b c\n".to_vec())),
        (
            r"printf '%s\n' a '' b | head -2",
            Input::Literal(b"a\n\nb\n".to_vec()),
        ),
        (
            r"printf 'a\r\nb\t' | tail -n1",
            Input::Literal(b"a\r\nb\t".to_vec()),
        ),
        (
            "printf '%s' abc def | head -n 0",
            Input::Literal(b"abcdef".to_vec()),
        ),
        ("command cat README.md", Input::NoPipe),
        ("  true&&head -n 2 ./src/lib.rs", Input::NoPipe),
        (": && tail -3 file", Input::NoPipe),
        ("test -f file && head -n 2 file", Input::NoPipe),
    ] {
        assert_eq!(parse(command).expect(command).input, input, "{command}");
    }

    for command in [
        "cat a | head -n 2 | tail",
        "cat a | head -n 2 || echo x",
        "cat a || head",
        "cat a |& head",
        "cat a | head -c 10",
        "cat a | head -n +2",
        "cat a | tail -f",
        "cat a | tail -n 12345678",
        "cat a | head file",
        "cat a | rg foo",
        "cat a | head 2>/dev/null",
        "cat a | head\n",
        "cat a | head; echo x",
        "cat a | head # rest",
        "cat a b | head",
        "cat - | head",
        "cat -n file | head",
        "cat ../secret | head",
        "cat /c/path | head",
        r"cat 'D:\dir\a' | head",
        "cat -- //server/share | head",
        "cat './a/../b' | head",
        "cat 'a:stream' | head",
        "cat 'nul.txt' | head",
        "cat 'COM2 .txt' | head",
        "cat 'hidden. ' | head",
        "cat 'COM¹.txt' | tail",
        "cat alias.LNK | tail",
        "cat *.log | head",
        "cat $file | head",
        "echo a | head $(echo hi)",
        "echo -n ignored | head",
        "echo -e 'a' | head",
        r"echo 'a\t' | head",
        "printf '%q' abc | head",
        "printf -v name %s foo | head",
        r"printf 'a\x00b' | head",
        "printf '%s' \"$HOME\" | head",
        "echo 'a|b' | tail",
        "echo $(x) | tail",
        "true && cat a && cat b",
        "false && cat file",
        "test -f a && cat b",
        "test -f a -o -f b && cat a",
        "test -r a && cat a",
        "test -f $file && cat a",
        "command -v cat",
        "command git status",
        "command cat",
        "command head -n 2",
        "git status && cat a",
        "true && node -e 'process.exit(256)'",
        "git ls-files | head -n 1",
    ] {
        assert!(
            parse(command).is_none(),
            "unexpected shortcut for {command:?}"
        );
    }
}

fn git_env(bash: &crate::env::BashDetection) -> Vec<(String, String)> {
    let mut env = build_child_env(Some(bash), None, true).vars;
    env.retain(|entry| {
        !changes_bash_semantics(&entry.0) && !requires_bash_startup(std::slice::from_ref(entry))
    });
    merge_extra_env_case_insensitive(
        &mut env,
        &[
            ("MSYS_NO_PATHCONV".into(), "1".into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("LC_ALL".into(), "C.UTF-8".into()),
            ("SHLVL".into(), "1".into()),
            (
                "PATH".into(),
                bash.path.parent().unwrap().display().to_string(),
            ),
            ("PATHEXT".into(), ".EXE".into()),
        ],
    );
    env
}

async fn compare_with_bash(
    bash: &Path,
    command: &str,
    cwd: &Path,
    env: &[(String, String)],
    expect_fast: bool,
) -> Vec<u8> {
    let plan = prepare_bash_micro(bash, command, cwd, env, false);
    assert_eq!(plan.is_some(), expect_fast, "{command:?}, {bash:?}");
    if let Some((spec, input)) = plan {
        assert_eq!(spec.cwd, cwd);
        assert_eq!(spec.env, env);
        assert_eq!(spec.has_stdin, input.is_some());
        assert!(spec.use_job);
        assert!(!spec.merge_stderr);
    }
    let expected = std::process::Command::new(bash)
        .args(["-c", "--", command])
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd)
        .output()
        .expect("reference Bash");
    let handle = launch(LaunchRequest {
        runtime: Runtime::Bash,
        executable: bash.to_owned(),
        command: command.into(),
        cwd: cwd.to_owned(),
        env: env.to_vec(),
        extra_env: Vec::new(),
        stdin: None,
        login: false,
        options: ExecOptions::default(),
        reachable_exits: ReachableExits::all_mcp(),
        spill_dir: None,
        stdout_tap: None,
        stderr_tap: None,
    })
    .await
    .expect("launch");
    assert_ne!(handle.pid(), 0, "expected a real child for {command:?}");
    handle.arm_timeout(Duration::from_secs(5));
    let snap = handle.wait_settled().await;
    assert!(!snap.timed_out, "{command}");
    assert_eq!(Some(snap.exit_code), expected.status.code(), "{command}");
    assert_eq!(handle.stdout().memory_head(), expected.stdout, "{command}");
    assert_eq!(handle.stderr().memory_head(), expected.stderr, "{command}");
    expected.stderr
}

#[tokio::test]
async fn bash_startup_diagnostics_survive_pipeline_and_single_command_fallback() {
    let Ok(bash) = detect_bash(false, Duration::from_secs(5), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test("startup_diagnostics: Git Bash unavailable");
        return;
    };
    let env = git_env(&bash);
    let cwd = std::env::temp_dir();
    let pipeline = "echo hello | head -1";
    for value in ["0", "1", "998"] {
        let mut custom = env.clone();
        merge_extra_env_case_insensitive(&mut custom, &[("SHLVL".into(), value.into())]);
        let stderr = compare_with_bash(&bash.path, pipeline, &cwd, &custom, true).await;
        assert!(stderr.is_empty(), "SHLVL={value}");
    }
    for value in [
        "",
        "-1",
        "+1",
        " 1",
        "1 ",
        "1.0",
        "0x01",
        "999",
        "1000",
        "99999999999999999",
    ] {
        assert!(
            requires_bash_startup(&[("shlvl".into(), value.into())]),
            "{value:?}"
        );
    }
    assert!(requires_bash_startup(&[(
        "bash_xtracefd".into(),
        String::new()
    )]));
    for (key, value) in [
        ("SHLVL", "999"),
        ("SHLVL", "1000"),
        ("BASH_XTRACEFD", "998"),
        ("BASH_COMPAT", "invalid"),
    ] {
        let mut custom = env.clone();
        merge_extra_env_case_insensitive(&mut custom, &[(key.into(), value.into())]);
        for command in [pipeline, "head --version"] {
            let stderr = compare_with_bash(&bash.path, command, &cwd, &custom, false).await;
            assert!(
                !stderr.is_empty(),
                "no reference diagnostic for {key}={value}"
            );
        }
    }
    // These variables alone can enable ~/.bashrc even for bash -c. Use an
    // isolated HOME and exercise the real startup reader without a connection.
    let home = cwd.join(format!("agyrs-micro-home-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&home).unwrap();
    let profile = home.join(".bashrc");
    fs::write(&profile, "echo startup-fixture >&2\n").unwrap();
    for key in ["SSH_CLIENT", "SSH2_CLIENT"] {
        let mut remote = env.clone();
        merge_extra_env_case_insensitive(
            &mut remote,
            &[
                ("HOME".into(), home.display().to_string()),
                ("SHLVL".into(), "0".into()),
                (key.into(), "127.0.0.1 22 22".into()),
            ],
        );
        for command in [pipeline, "head --version"] {
            let stderr = compare_with_bash(&bash.path, command, &cwd, &remote, false).await;
            assert_eq!(stderr, b"startup-fixture\n", "{key}");
        }
    }
    fs::remove_file(profile).unwrap();
    fs::remove_dir(home).unwrap();

    let mut combined = env;
    merge_extra_env_case_insensitive(
        &mut combined,
        &[
            ("SHLVL".into(), "1000".into()),
            ("BASH_XTRACEFD".into(), "998".into()),
        ],
    );
    let stderr = compare_with_bash(&bash.path, pipeline, &cwd, &combined, false).await;
    assert!(stderr.iter().filter(|&&b| b == b'\n').count() >= 2);
}

#[tokio::test]
async fn micro_plans_match_git_bash_bytes_status_and_error_fallbacks() {
    let Ok(bash) = detect_bash(false, Duration::from_secs(5), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test("micro_plans: Git Bash unavailable");
        return;
    };
    let env = git_env(&bash);
    let cwd = std::env::temp_dir().join(format!("agyrs micro-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(cwd.join("dir")).unwrap();
    fs::write(cwd.join("dir/a b"), "first  \r\n\r\n中文\nlast").unwrap();
    fs::write(cwd.join("binary"), b"\x00a\x1a\xff\xfe\r\nx\r\ny").unwrap();
    fs::write(cwd.join("exact"), b"xyz\n".repeat(MAX_INPUT as usize / 4)).unwrap();
    fs::write(cwd.join("large"), vec![b'a'; MAX_INPUT as usize + 1]).unwrap();
    fs::write(cwd.join("empty"), []).unwrap();
    fs::write(cwd.join("lines.txt"), b"1\n2\n3\n4\n5\n6\n").unwrap();
    fs::write(cwd.join("中文.txt"), "甲\r\n乙\n").unwrap();

    for command in [
        "cat './dir/a b' | head -n 2",
        "cat -- 'dir/a b' | tail -2",
        "cat binary | head -n 2",
        "cat empty | tail",
        "cat 中文.txt | tail -1",
        "true && head -n1 中文.txt",
        r"printf '%s\n' '甲 乙' | head",
        "echo '你好' | tail",
        "cat exact | head -n 1",
        "cat exact | tail -n1",
        "echo 'hello world' | head",
        r"printf '%s\n' x '' y | tail -n 2",
        r"printf 'a\r\nb\n' | head -n 2",
        "printf '%s' | head",
        "true && cat 'dir/a b'",
        "test -f 'dir/a b' && tail -1 'dir/a b'",
        ": && tail -n 2 binary",
        "command head -n 1 binary",
    ] {
        compare_with_bash(&bash.path, command, &cwd, &env, true).await;
    }
    for command in [
        // The three-stage control in scripts/bench-shell-startup.mjs must fall back.
        "cat lines.txt | head -5 | tail -1",
        "cat absent | head -n 1",
        "cat dir | tail -1",
        "cat large | tail -n 1",
        "false && cat absent",
        "true && cat absent",
        "test -f absent && cat absent",
        "test -f dir && head dir",
        "command head -n 1 absent",
    ] {
        compare_with_bash(&bash.path, command, &cwd, &env, false).await;
    }
    let command = "cat binary | head -n 2";
    for (key, val) in [
        ("MSYS_NO_PATHCONV", "0"),
        ("SHELLOPTS", "pipefail"),
        ("BASH_ENV", "custom"),
        ("BASHOPTS", "expand_aliases"),
        ("BASH_FUNC_cat%%", "() { echo shadow; }"),
        ("BASH_FUNC_head%%", "() { echo shadow; }"),
    ] {
        let mut custom = env.clone();
        merge_extra_env_case_insensitive(&mut custom, &[(key.into(), val.into())]);
        assert!(
            prepare_bash_micro(&bash.path, command, &cwd, &custom, true).is_none(),
            "{key}"
        );
    }
    let mut custom = env.clone();
    merge_extra_env_case_insensitive(&mut custom, &[("LC_ALL".into(), "C".into())]);
    assert!(prepare_bash_micro(&bash.path, "echo '你好' | head", &cwd, &custom, false).is_none());
    fs::write(
        cwd.join("override.sh"),
        "head() { echo from-profile; return 7; }\n",
    )
    .unwrap();
    merge_extra_env_case_insensitive(&mut custom, &[("BASH_ENV".into(), "./override.sh".into())]);
    compare_with_bash(&bash.path, command, &cwd, &custom, false).await;
    let mut shadow = env.clone();
    let path = format!("{};{}", cwd.display(), env_value(&env, "PATH").unwrap());
    merge_extra_env_case_insensitive(&mut shadow, &[("PATH".into(), path)]);
    fs::write(cwd.join("head.exe"), b"MZ-test").unwrap();
    assert!(prepare_bash_micro(&bash.path, command, &cwd, &shadow, false).is_none());
    fs::remove_file(cwd.join("head.exe")).unwrap();
    fs::write(cwd.join("cat"), b"echo custom").unwrap();
    assert!(prepare_bash_micro(&bash.path, command, &cwd, &shadow, false).is_none());
    fs::remove_dir_all(cwd).unwrap();
}
