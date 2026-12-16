use super::*;

fn base_ctx<'a>(command: &'a str, stderr: &'a str) -> FailureHintContext<'a> {
    FailureHintContext {
        exit_code: 1,
        command,
        runtime: Runtime::Bash,
        merge_stderr: false,
        stdout: "",
        stderr,
        stdout_tail: None,
        stderr_tail: None,
        stdout_channel: None,
        stderr_channel: None,
        known_python_dir: None,
    }
}

#[test]
fn empty_search_requires_an_unambiguous_command_and_complete_silent_streams() {
    for (command, runtime) in [
        ("rg -n 'not|here' src", Runtime::Bash),
        ("grep -q needle 'with spaces.txt'", Runtime::Bash),
        ("git grep -F missing", Runtime::Bash),
        ("rg -nL -g '*.rs' missing", Runtime::Bash),
        ("grep -nevalue -- -L", Runtime::Bash),
        ("git grep --fixed-strings -- -v", Runtime::Bash),
        ("RG.EXE -e missing", Runtime::Pwsh),
        (r"'C:/Program Files/bin/grep.exe' abc", Runtime::Bash),
    ] {
        let mut ctx = base_ctx(command, "");
        ctx.runtime = runtime;
        assert!(
            diagnose_failure_hint(&ctx)
                .unwrap()
                .starts_with("No matches."),
            "{command}"
        );
        ctx.merge_stderr = true;
        assert!(diagnose_failure_hint(&ctx).is_some(), "{command}");
        ctx.stdout = "error";
        assert_eq!(diagnose_failure_hint(&ctx), None, "{command}");
    }
    for command in [
        "rg",
        "rg --files src",
        "rg --type-list",
        "rg --files-without-match agyrs README.md",
        "rg --invert-match agyrs README.md",
        "rg -iv agyrs README.md",
        "rg -e -- -v README.md",
        "rg --max-count=0 agyrs README.md",
        "grep -im0 agyrs README.md",
        "grep -Tv agyrs README.md",
        "grep -inL agyrs README.md",
        "grep --files-without-match agyrs README.md",
        "git grep -L agyrs -- README.md",
        "git grep -niL agyrs -- README.md",
        "git grep --files-without agyrs -- README.md",
        "git grep --not -e agyrs -- README.md",
        "rgx test",
        "git status",
        "git grep",
        "echo rg",
        "rg abc || false",
        "rg abc && false",
        "rg abc | grep xyz",
        "grep abc 2>/dev/null",
        "rg abc; exit 1",
        "rg $pattern",
        "rg abc\nexit 1",
        "rg.cmd missing",
        "python -c 'rg abc'",
    ] {
        assert_eq!(
            diagnose_failure_hint(&base_ctx(command, "")),
            None,
            "{command}"
        );
    }
    let mut ctx = base_ctx("rg absent", "");
    for code in [0, -1, 2, 127] {
        ctx.exit_code = code;
        assert_eq!(diagnose_failure_hint(&ctx), None, "exit={code}");
    }
    ctx.exit_code = 1;
    ctx.runtime = Runtime::Python;
    assert_eq!(diagnose_failure_hint(&ctx), None);
    ctx.runtime = Runtime::Bash;
    ctx.stderr_tail = Some("error");
    assert_eq!(diagnose_failure_hint(&ctx), None);
    ctx.stderr_tail = None;
    ctx.stderr = "permission denied";
    assert!(
        diagnose_failure_hint(&ctx)
            .unwrap()
            .contains("refused access")
    );
    ctx.stderr = "";
    let partial = OutputChannel::new(StreamEncoding::Auto, true);
    partial.finish_interrupted();
    ctx.stderr_channel = Some(&partial);
    assert_eq!(diagnose_failure_hint(&ctx), None);
    let raw = OutputChannel::new(StreamEncoding::Auto, true);
    raw.push(b"\x1b[0m");
    raw.finish();
    ctx.stderr_channel = Some(&raw);
    assert_eq!(diagnose_failure_hint(&ctx), None);
    let empty = OutputChannel::new(StreamEncoding::Auto, true);
    empty.finish();
    ctx.stderr_channel = Some(&empty);
    assert!(diagnose_failure_hint(&ctx).is_some());
}

#[test]
fn native_search_classification_uses_argv_without_retaining_or_echoing_it() {
    let cwd = Path::new(r"C:\work");
    let mut ctx = base_ctx("git", "");
    ctx.runtime = Runtime::Native;
    let mut settings = FailureHintSettings::default();
    for (program, args, expected) in [
        ("git.exe", vec!["grep", "private-pattern"], true),
        ("git.exe", vec!["diff", "--exit-code"], false),
        ("git.exe", vec!["grep", "-inL", "private-pattern"], false),
        ("grep.exe", vec!["-iv", "private-pattern"], false),
        (
            "rg.exe",
            vec!["--files-without-match", "private-pattern"],
            false,
        ),
        ("rg.exe", vec!["-nL", "private-pattern"], true),
        ("grep.exe", vec!["private-pattern"], true),
        ("rg.exe", vec!["--files", "private-pattern"], false),
        ("rg.exe", vec!["private-pattern"], true),
        ("rg.cmd", vec!["private-pattern"], false),
    ] {
        settings.set_native_search(
            &cwd.join(program),
            &args.into_iter().map(String::from).collect::<Vec<_>>(),
        );
        let hint = settings.settled_hint(&ctx, cwd);
        assert_eq!(hint.is_some(), expected, "{program}");
        assert!(!format!("{settings:?}{hint:?}").contains("private-pattern"));
    }
}

#[test]
fn diagnoses_apply_patch_and_ignores_unknown_missing_tools() {
    let mut unknown = base_ctx(
        "totally_custom_tool",
        "bash: line 1: totally_custom_tool: command not found\n",
    );
    unknown.exit_code = 127;
    assert_eq!(diagnose_failure_hint(&unknown), None);

    // apply_patch hint
    let mut patch = base_ctx("apply_patch", "bash: apply_patch: command not found\n");
    patch.exit_code = 127;
    let hint = diagnose_failure_hint(&patch).expect("apply_patch misuse hint expected");
    assert!(hint.contains("apply_edits"), "hint={hint}");
    assert!(hint.contains("file editing"), "hint={hint}");
    assert!(hint.contains("git apply"), "hint={hint}");
    assert!(!hint.contains("edit_file") && !hint.contains("apply_patch"));

    let codex = diagnose_for_host(&patch, HostKind::Codex, None, false).unwrap();
    assert!(codex.contains("apply_patch tool") && codex.contains("apply_edits"));
    assert!(!codex.contains("edit_file") && !codex.contains("write_file"));
    let agy = diagnose_for_host(&patch, HostKind::Antigravity, None, false).unwrap();
    assert!(agy.contains("edit_file") && agy.contains("write_file") && agy.contains("apply_edits"));
    assert!(!agy.contains("apply_patch"));
}

#[test]
fn reports_only_the_filtered_count_on_failure_and_preserves_diagnostics() {
    let env = crate::env::build_child_env_from(
        &[
            ("AGYRS_SHELL_SCRUB_ENV".into(), "1".into()),
            ("AGYRS_SHELL_PRESERVE_ENV".into(), "KEEP_TOKEN".into()),
            ("KEEP_TOKEN".into(), "synthetic".into()),
            ("TEST_TOKEN".into(), "synthetic".into()),
            ("test_token".into(), "duplicate".into()),
            ("TEST_PASSWORD".into(), "synthetic".into()),
        ],
        None,
        None,
        false,
    );
    let settings = FailureHintSettings::new(HostKind::Codex, &env);
    let cwd = Path::new(r"C:\work");
    let mut ctx = base_ctx("tool", "");
    assert_eq!(settings.scrubbed_count(1), Some(2));
    assert_eq!(
        settings.settled_hint(&ctx, cwd).unwrap(),
        "Child environment filtered (scrubbed_env_count=2)."
    );
    assert_eq!(FailureHintSettings::default().settled_hint(&ctx, cwd), None);
    for code in [0, -1] {
        ctx.exit_code = code;
        assert_eq!(settings.settled_hint(&ctx, cwd), None);
    }
    ctx.exit_code = 137;
    let crash = settings.settled_hint(&ctx, cwd).unwrap();
    assert!(crash.contains("SIGKILL") && crash.contains("scrubbed_env_count=2"));
    ctx.exit_code = 127;
    ctx.command = "apply_patch";
    ctx.stderr = "bash: apply_patch: command not found\n";
    let hint = settings.settled_hint(&ctx, cwd).unwrap();
    assert!(hint.contains("apply_patch tool") && hint.contains("scrubbed_env_count=2"));
    assert!(!hint.contains("TEST_") && !hint.contains("synthetic"));
}

#[test]
fn file_lock_errors_resolve_one_local_file_within_the_shared_budget() {
    let cwd = Some(Path::new(r"C:\work\build"));
    for (error, expected) in [
        (
            r"LINK : fatal error LNK1104: cannot open file '..\a b.lib'",
            r"C:\work\a b.lib",
        ),
        (r"EBUSY: unlink '/d/project/out.js'", r"D:\project\out.js"),
        (
            r#"Task "build.log" failed: EBUSY: unlink 'target.exe'"#,
            r"C:\work\build\target.exe",
        ),
        (
            r#"Task "build.log" failed to open 'target.exe' (os error 32) [log 'details.log']"#,
            r"C:\work\build\target.exe",
        ),
        (
            r#"Task "build.log" failed: EBUSY: unlink D:\bin\target.exe"#,
            r"D:\bin\target.exe",
        ),
        (
            r"[WinError 32] 'relative.txt'",
            r"C:\work\build\relative.txt",
        ),
        (r"C:\bin\app.exe: sharing violation", r"C:\bin\app.exe"),
        (r"另一个程序正在使用“D:\工具.exe”", r"D:\工具.exe"),
        (
            "failed to remove file `target/app.exe`\r\n\r\nCaused by:\r\n  (os error 32)",
            r"C:\work\build\target\app.exe",
        ),
    ] {
        let hint = file_lock::hint(error, "LNK1104: 'second.txt'", cwd, |path, budget| {
            assert_eq!(path, Path::new(expected), "{error}");
            assert!(!budget.is_zero() && budget <= Duration::from_millis(300));
            let owner = |pid, name: &str| crate::win32::FileLockOwner {
                pid,
                name: name.into(),
                image_path: r"C:\private\image.exe".into(),
                command_line: "tool --token secret".into(),
            };
            Ok(FileLocksInfo {
                total: 4,
                owners: vec![
                    owner(11, "build.exe"),
                    owner(12, r"C:\private\path.exe"),
                    owner(13, "token=secret.exe"),
                    owner(14, "more.exe"),
                ],
                truncated: false,
            })
        });
        assert_eq!(
            hint.as_deref(),
            Some("locked_by=build.exe (PID 11), PID 12, PID 13, +1 more.")
        );
    }
}

#[test]
fn file_lock_lookup_skips_unrelated_errors_unsafe_paths_and_success() {
    let cwd = Path::new(r"C:\work");
    let unexpected = |_: &Path, _: Duration| panic!("unexpected Restart Manager probe");
    for error in [
        "access denied: 'out.exe' (os error 5)",
        "os error 320: 'out.exe'",
        "LNK11040: 'out.exe'",
        "NOT_EBUSY: 'out.exe'",
        "sharing violations: 'out.exe'",
    ] {
        assert_eq!(file_lock::hint(error, "", Some(cwd), unexpected), None);
    }
    for path in [
        r"\\server\share\a.txt",
        r"\\?\UNC\server\share\a.txt",
        r"\\.\pipe\demo",
        r"C:relative",
        r"\drive-rooted",
        r"C:\file:stream",
        r"C:\nul.txt",
        "a\0b",
    ] {
        let error = format!("EBUSY: '{path}'");
        let hint = file_lock::hint(&error, "", Some(cwd), unexpected).unwrap();
        assert!(hint.contains("agyrs file-locks FILE") && !hint.contains(path));
    }
    let unrelated = "failed to open 'unrelated.txt'";
    let hint = file_lock::hint(unrelated, "os error 32", Some(cwd), unexpected).unwrap();
    assert!(hint.contains("agyrs file-locks FILE"));
    let mut ctx = base_ctx("link", "LNK1104: 'out.exe'");
    for code in [0, -1] {
        ctx.exit_code = code;
        assert_eq!(FailureHintSettings::default().settled_hint(&ctx, cwd), None);
    }
}

#[test]
fn linker_open_failure_without_an_owner_is_not_a_lock_diagnosis() {
    let error = "LINK : fatal error LNK1104: cannot open file 'missing.lib'";
    let hint = file_lock::hint(error, "", Some(Path::new(r"C:\work")), |path, _| {
        assert_eq!(path, Path::new(r"C:\work\missing.lib"));
        Err(std::io::ErrorKind::NotFound.into())
    });
    assert!(hint.is_none());
}

#[test]
fn file_lock_prefers_explicit_conflicts_over_linker_open_failures() {
    let cwd = Some(Path::new(r"C:\work"));
    let linker = "LINK : fatal error LNK1104: cannot open file 'missing.lib'";
    let busy = "EBUSY: unlink 'locked.exe'";
    for (stderr, stdout) in [
        (format!("{linker}\n{busy}"), ""),
        (format!("{busy}\n{linker}"), ""),
        (format!("{linker}; {busy}"), ""),
        (
            format!("{linker}; failed to open 'locked.exe' (os error 32)"),
            "",
        ),
        (linker.to_owned(), busy),
        (busy.to_owned(), linker),
        (busy.to_owned(), "EBUSY: 'second.txt'"),
    ] {
        let mut queried = false;
        let hint = file_lock::hint(&stderr, stdout, cwd, |path, _| {
            queried = true;
            assert_eq!(path, Path::new(r"C:\work\locked.exe"));
            Err(io::ErrorKind::TimedOut.into())
        });
        assert!(queried);
        assert!(hint.unwrap().contains("agyrs file-locks FILE"));
    }
    for error in [format!("{linker}\nEBUSY"), format!("EBUSY\n{linker}")] {
        let hint = file_lock::hint(&error, "", cwd, |_, _| panic!("unrelated query"));
        assert!(hint.unwrap().contains("agyrs file-locks FILE"));
    }
}

#[test]
fn file_lock_timeout_or_missing_owners_preserves_the_original_diagnostic() {
    let error = "EBUSY: open 'private.txt'";
    let original = diagnose_failure_hint(&base_ctx("tool", error)).unwrap();
    assert!(original.contains("agyrs file-locks FILE"));
    for result in [
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "private query detail",
        )),
        Err(io::ErrorKind::WouldBlock.into()),
        Ok(FileLocksInfo {
            total: 0,
            owners: vec![],
            truncated: false,
        }),
    ] {
        let mut queried = false;
        let hint = file_lock::hint(error, "", Some(Path::new(r"C:\work")), |path, _| {
            queried = true;
            assert_eq!(path, Path::new(r"C:\work\private.txt"));
            result
        });
        assert!(queried);
        assert_eq!(hint.as_ref(), Some(&original));
    }
}

#[test]
fn skips_tap_subtest_and_ok_lines_when_diagnosing() {
    let tap_only = "# Subtest: handles EBUSY sharing violation and EADDRINUSE :8080\nok 1 - handles EBUSY and EADDRINUSE :8080\nactual failure without known code\n";
    let ctx = base_ctx("node --test", tap_only);
    assert_eq!(diagnose_failure_hint(&ctx), None);

    let tap_with_real_err =
        "# Subtest: lock test\nok 1 - setup\nError: EBUSY: resource busy or locked\n";
    let ctx_real = base_ctx("node --test", tap_with_real_err);
    assert!(
        diagnose_failure_hint(&ctx_real)
            .unwrap()
            .contains("file-locks")
    );
}

#[test]
fn diagnoses_git_bash_drive_paths_on_failure_across_split_and_merged_streams() {
    let missing = "rg: \x1b[31m/d/private\x1b[0m: 系统找不到指定的路径。 (os error 3)";
    let mut ctx = base_ctx("rg needle /d/private", missing);
    let expected = diagnose_failure_hint(&ctx).expect("drive-path hint");
    assert!(expected.contains("D:/...") && expected.contains("cygpath -m"));
    assert!(!expected.contains("private"));
    ctx.stderr = "initial output";
    ctx.stderr_tail = Some(missing);
    assert_eq!(diagnose_failure_hint(&ctx).as_ref(), Some(&expected));
    ctx.stderr_tail = None;
    ctx.stdout = missing;
    assert_eq!(diagnose_failure_hint(&ctx), None);
    ctx.stderr = "";
    assert_eq!(diagnose_failure_hint(&ctx).as_ref(), Some(&expected));
    ctx.merge_stderr = true;
    ctx.stdout = "initial output";
    ctx.stdout_tail = Some(missing);
    assert_eq!(diagnose_failure_hint(&ctx).as_ref(), Some(&expected));
    ctx.runtime = Runtime::Pwsh;
    assert_eq!(diagnose_failure_hint(&ctx), None);
    ctx.runtime = Runtime::Bash;
    for code in [0, -1] {
        ctx.exit_code = code;
        assert_eq!(diagnose_failure_hint(&ctx), None);
    }
}

#[test]
fn git_bash_path_hint_ignores_tap_and_preserves_more_specific_diagnostics() {
    let mut ctx = base_ctx(
        "node --test",
        "# Subtest: /d/a ENOENT\nok 1 - /d/b ENOENT\n",
    );
    assert_eq!(diagnose_failure_hint(&ctx), None);
    ctx.stderr = "error: /d/private";
    ctx.stderr_tail = Some("file not found");
    assert_eq!(diagnose_failure_hint(&ctx), None);
    ctx.stderr = "EBUSY: sharing violation\nrg: /d/private: file not found";
    assert!(diagnose_failure_hint(&ctx).unwrap().contains("file-locks"));
}

#[test]
fn requires_same_line_listen_or_bind_for_10013_hint() {
    // Bare 10013 without listen/bind -> None
    let bare = base_ctx(
        "app.exe",
        "OSError: [WinError 10013] An attempt was made to access a socket in a way forbidden by its access permissions",
    );
    assert_eq!(diagnose_failure_hint(&bare), None);

    // `bind` on a different line -> None
    let split_lines = base_ctx("app.exe", "starting bind phase\nError: os error 10013\n");
    assert_eq!(diagnose_failure_hint(&split_lines), None);

    // Same line with `listen` + 10013 -> excluded port range hint
    let same_line = base_ctx(
        "node server.js",
        "Error: listen EACCES: permission denied 0.0.0.0:3000",
    );
    let hint = diagnose_failure_hint(&same_line).unwrap();
    assert!(hint.contains("--check-excluded"));

    let zh_same_line = base_ctx(
        "go run .",
        "listen tcp :5000: bind: 以一种访问权限不允许的方式做了一个访问套接字的尝试。",
    );
    assert!(
        diagnose_failure_hint(&zh_same_line)
            .unwrap()
            .contains("excludedportrange")
    );
}

#[test]
fn extracts_tcp_udp_and_named_pipe_10048_conflicts() {
    // IPv4
    let ipv4 = base_ctx(
        "node srv.js",
        "Error: listen EADDRINUSE: address already in use 127.0.0.1:8080",
    );
    assert!(
        diagnose_failure_hint(&ipv4)
            .unwrap()
            .contains("(port 8080)")
    );

    // IPv6 dual-stack :::3000
    let ipv6 = base_ctx(
        "node srv.js",
        "Error: listen EADDRINUSE: address already in use :::3000",
    );
    assert!(
        diagnose_failure_hint(&ipv6)
            .unwrap()
            .contains("(port 3000)")
    );

    // Bracketed IPv6 [::1]:9090 and Chinese WinError 10048
    let zh = base_ctx(
        "app.exe",
        "listen tcp [::1]:9090: bind: 通常每个套接字地址(协议/网络地址/端口)只允许使用一次。",
    );
    assert!(diagnose_failure_hint(&zh).unwrap().contains("(port 9090)"));

    // Bare `:5173`
    let bare_port = base_ctx("go run .", "listen tcp :5173: bind: os error 10048");
    let bare_hint = diagnose_failure_hint(&bare_port).unwrap();
    assert!(bare_hint.contains("(port 5173)"));
    assert!(bare_hint.contains("port-listeners"));
}

#[test]
fn diagnoses_store_python_and_encoding_override() {
    // Store Python alias
    let mut py = base_ctx(
        "python -c 'print(1)'",
        "Python was not found; run without arguments to install from the Microsoft Store",
    );
    py.exit_code = 9009;
    py.known_python_dir = Some(Path::new(r"C:\Python312"));
    let py_hint = diagnose_failure_hint(&py).unwrap();
    assert!(py_hint.contains(r"C:\Python312"));

    // Encoding override hint: split stream with non-zero stderr hints stderr_encoding,
    // and only hints stdout_encoding when stderr has 0 bytes!
    // Line 1 is valid UTF-8 containing U+FFFD (so Auto line-by-line decoding preserves U+FFFD
    // regardless of the host Windows ANSI code page, e.g. CP936 or CP1252); line 2 is invalid UTF-8.
    let bad_bytes: &[u8] = b"\xEF\xBF\xBD\n\xFF\xFE\x80\x81";
    let stdout_ch = OutputChannel::new(StreamEncoding::Auto, true);
    let stderr_ch = OutputChannel::new(StreamEncoding::Auto, true);
    stdout_ch.push(bad_bytes);
    stdout_ch.finish();
    stderr_ch.finish();

    // Check with stderr == 0 bytes: triggers stdout_encoding only when Auto decode produces U+FFFD
    let decoded_stdout = decode_bytes(&stdout_ch.memory_head(), StreamEncoding::Auto, true);
    assert!(
        decoded_stdout.contains('\u{FFFD}'),
        "expected replacement char for invalid raw bytes, got {decoded_stdout:?}"
    );
    let ctx_out = FailureHintContext {
        exit_code: 1,
        command: "legacy.exe",
        runtime: Runtime::Bash,
        merge_stderr: false,
        stdout: &decoded_stdout,
        stderr: "",
        stdout_tail: None,
        stderr_tail: None,
        stdout_channel: Some(&stdout_ch),
        stderr_channel: Some(&stderr_ch),
        known_python_dir: None,
    };
    let out_hint = diagnose_failure_hint(&ctx_out).expect("stdout encoding hint expected");
    assert!(out_hint.contains("options.encoding"));

    // If stderr has bytes (even plain ASCII), must NOT hint stdout_encoding
    let stderr_nonempty = OutputChannel::new(StreamEncoding::Auto, true);
    stderr_nonempty.push(b"plain ascii error");
    stderr_nonempty.finish();
    let ctx_err_nonempty = FailureHintContext {
        stderr: "plain ascii error",
        stderr_channel: Some(&stderr_nonempty),
        ..ctx_out
    };
    assert_eq!(diagnose_failure_hint(&ctx_err_nonempty), None);

    // If stderr itself contains U+FFFD from invalid non-UTF-8 bytes, hints stderr_encoding
    let stderr_bad = OutputChannel::new(StreamEncoding::Auto, true);
    stderr_bad.push(bad_bytes);
    stderr_bad.finish();
    let ctx_err_bad = FailureHintContext {
        exit_code: 1,
        command: "legacy.exe",
        runtime: Runtime::Bash,
        merge_stderr: false,
        stdout: "",
        stderr: "broken \u{FFFD} msg",
        stdout_tail: None,
        stderr_tail: None,
        stdout_channel: Some(&stdout_ch),
        stderr_channel: Some(&stderr_bad),
        known_python_dir: None,
    };
    assert!(
        diagnose_failure_hint(&ctx_err_bad)
            .unwrap()
            .contains("options.encoding")
    );
}

#[test]
fn diagnoses_windows_dll_init_and_msys_shared_section_crashes() {
    let dll_init = FailureHintContext {
        exit_code: -1_073_741_502, // 0xC0000142
        command: "git status",
        runtime: Runtime::Bash,
        merge_stderr: false,
        stdout: "",
        stderr: "",
        stdout_tail: None,
        stderr_tail: None,
        stdout_channel: None,
        stderr_channel: None,
        known_python_dir: None,
    };
    let hint = diagnose_failure_hint(&dll_init).expect("0xC0000142 must produce crash hint");
    assert!(hint.contains("0xC0000142"));
    assert!(hint.contains("Prior side effects may exist"));

    let shm_conflict = FailureHintContext {
        exit_code: 1,
        command: "bash -c 'echo hi'",
        runtime: Runtime::Bash,
        merge_stderr: false,
        stdout: "",
        stderr: "      0 [main] bash 1234 C:\\Program Files\\Git\\usr\\bin\\bash.exe: *** fatal error - CreateFileMapping S-1-5-21-12345, Win32 error 5.  Terminating.",
        stdout_tail: None,
        stderr_tail: None,
        stdout_channel: None,
        stderr_channel: None,
        known_python_dir: None,
    };
    let shm_hint =
        diagnose_failure_hint(&shm_conflict).expect("MSYS shared section error must match");
    assert!(shm_hint.contains("MSYS"));
    assert!(shm_hint.contains("do not switch shells"));

    // Sentinel -1 (pre-launch / admission failure) must not be misdiagnosed as a child crash.
    let sentinel = FailureHintContext {
        exit_code: -1,
        stderr: "CreateFileMapping S-1-5-21-12345, Win32 error 5",
        ..shm_conflict
    };
    assert_eq!(diagnose_failure_hint(&sentinel), None);

    // Other negative Windows NTSTATUS crash codes are still inspected for stderr rules (e.g. file lock).
    let access_violation_with_lock = FailureHintContext {
        exit_code: -1_073_741_819, // 0xC0000005
        stderr: "EBUSY: resource busy",
        ..dll_init
    };
    assert!(
        diagnose_failure_hint(&access_violation_with_lock)
            .unwrap()
            .contains("file-locks")
    );
}

#[test]
fn detects_only_long_standalone_sleep_commands() {
    assert!(is_long_standalone_sleep("sleep 20", Runtime::Bash));
    assert!(is_long_standalone_sleep(
        "  /usr/bin/sleep 30s ",
        Runtime::Bash
    ));
    assert!(is_long_standalone_sleep("sleep.exe 1m", Runtime::Bash));
    assert!(is_long_standalone_sleep(
        "Start-Sleep -Seconds 25",
        Runtime::Pwsh
    ));
    assert!(is_long_standalone_sleep(
        "start-sleep -Milliseconds 20000",
        Runtime::Pwsh
    ));
    assert!(is_long_standalone_sleep("Start-Sleep 20", Runtime::Pwsh));

    assert!(!is_long_standalone_sleep("sleep 19", Runtime::Bash));
    assert!(!is_long_standalone_sleep(
        "sleep 30 && echo done",
        Runtime::Bash
    ));
    assert!(!is_long_standalone_sleep("sleep 30; ls", Runtime::Bash));
    assert!(!is_long_standalone_sleep("sleep $DELAY", Runtime::Bash));
    assert!(!is_long_standalone_sleep(
        "sleep 30\necho next",
        Runtime::Bash
    ));
    assert!(!is_long_standalone_sleep(
        "Start-Sleep -Seconds 10",
        Runtime::Pwsh
    ));
    assert!(!is_long_standalone_sleep(
        "Start-Sleep -Milliseconds 19999",
        Runtime::Pwsh
    ));
    assert!(!is_long_standalone_sleep("sleep 30", Runtime::Python));
}

#[tokio::test]
async fn diagnoses_access_denied_os_error_5_with_av_and_icacls_guidance() {
    let ctx = base_ctx("cargo test", "error: failed to run binary (os error 5)\n");
    let hint = diagnose_failure_hint(&ctx).expect("os error 5 should match access denied hint");
    assert!(hint.contains("antivirus"));
    assert!(hint.contains("Low Mandatory Level"));
    assert!(hint.contains("icacls"));

    let spawn_err = io::Error::from_raw_os_error(5);
    let desc = describe_spawn_failure(
        &spawn_err,
        Path::new(r"C:\work"),
        Path::new(r"C:\Git\usr\bin\bash.exe"),
        Runtime::Bash,
    )
    .await;
    assert!(desc.hint.contains("os error 5"));
    assert!(desc.hint.contains("antivirus"));
    assert!(desc.hint.contains("icacls"));
}

#[test]
fn routes_failure_hints_to_cli_diag_commands() {
    let lock_ctx = base_ctx("rm locked.txt", "Error: EBUSY: resource busy\n");
    let lock_hint = diagnose_failure_hint(&lock_ctx).unwrap();
    assert!(lock_hint.contains("agyrs file-locks FILE --json"));
    assert!(!lock_hint.contains("Use file_locks"));

    let conflict_ctx = base_ctx("go run .", "listen tcp :5173: bind: os error 10048\n");
    let conflict_hint = diagnose_failure_hint(&conflict_ctx).unwrap();
    assert!(conflict_hint.contains("agyrs port-listeners 5173 --json"));
    assert!(!conflict_hint.contains("call port_listeners"));

    let refused_ctx = base_ctx("node srv.js", "Error: listen EACCES 0.0.0.0:3000\n");
    let refused_hint = diagnose_failure_hint(&refused_ctx).unwrap();
    assert!(refused_hint.contains("agyrs port-listeners PORT --check-excluded --json"));
    assert!(!refused_hint.contains("use port_listeners"));

    let mut crash_ctx = base_ctx("git status", "");
    crash_ctx.exit_code = -1_073_741_502;
    let crash_hint = diagnose_failure_hint(&crash_ctx).unwrap();
    assert!(crash_hint.contains("agyrs doctor --json"));
}

#[test]
fn handles_pwsh_store_python_timestamps_in_ports_and_ssh_publickey_exclusions() {
    // 1. Microsoft Store python3 alias hint works in PowerShell (`Runtime::Pwsh`) too.
    let mut pwsh_py = base_ctx(
        "python3 --version",
        "Python was not found; run without arguments to install from the Microsoft Store, or disable this shortcut from Settings.\n",
    );
    pwsh_py.runtime = Runtime::Pwsh;
    pwsh_py.exit_code = 9009;
    let py_dir = Path::new(r"C:\Python312");
    pwsh_py.known_python_dir = Some(py_dir);
    let py_hint = diagnose_failure_hint(&pwsh_py).expect("pwsh python3 alias should emit hint");
    assert!(py_hint.contains("WindowsApps alias"));
    assert!(py_hint.contains("C:\\Python312"));

    // 2. HH:MM:SS timestamps on EADDRINUSE lines must not be misidentified as port numbers.
    let ts_only = base_ctx(
        "node server.js",
        "[12:34:56] Error: listen EADDRINUSE: address already in use\n",
    );
    let ts_only_hint = diagnose_failure_hint(&ts_only).expect("EADDRINUSE hint");
    assert!(!ts_only_hint.contains("(port"));
    assert!(ts_only_hint.contains("port-listeners"));

    let ts_single_digit = base_ctx("node server.js", "01:02:00 Error: EADDRINUSE\n");
    let ts_single_hint = diagnose_failure_hint(&ts_single_digit).expect("EADDRINUSE hint");
    assert!(!ts_single_hint.contains("(port"), "hint={ts_single_hint}");

    let ts_with_port = base_ctx(
        "node server.js",
        "2026-12-04T12:34:56.789-05:30: Error: listen EADDRINUSE :::3000\n",
    );
    let ts_port_hint = diagnose_failure_hint(&ts_with_port).expect("EADDRINUSE hint with port");
    assert!(ts_port_hint.contains("(port 3000)"), "hint={ts_port_hint}");
    assert!(!ts_port_hint.contains("34"), "hint={ts_port_hint}");
    assert!(!ts_port_hint.contains("56"), "hint={ts_port_hint}");

    // IPv6 bracketed endpoints containing similar hex pairs still extract the real port.
    let ipv6_ctx = base_ctx(
        "node server.js",
        "Error: listen EADDRINUSE [2001:db8:12:34:56::1]:8080\n",
    );
    let ipv6_hint = diagnose_failure_hint(&ipv6_ctx).expect("IPv6 EADDRINUSE hint");
    assert!(ipv6_hint.contains("8080"), "hint={ipv6_hint}");

    // 3. SSH publickey auth failure must NOT trigger Windows icacls / antivirus guidance.
    let ssh_ctx = base_ctx(
        "git fetch origin",
        "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n",
    );
    assert_eq!(diagnose_failure_hint(&ssh_ctx), None);

    let ssh_multi_ctx = base_ctx(
        "ssh host",
        "Permission denied (gssapi-keyex,publickey,keyboard-interactive).\n",
    );
    assert_eq!(diagnose_failure_hint(&ssh_multi_ctx), None);

    // Real filesystem `Permission denied` still gets Windows access-denied guidance.
    let fs_ctx = base_ctx("bash ./run.sh", "bash: ./run.sh: Permission denied\n");
    let fs_hint = diagnose_failure_hint(&fs_ctx).expect("filesystem permission denied hint");
    assert!(fs_hint.contains("icacls"));
}

#[test]
fn port_conflict_ignores_file_line_columns_and_bracket_error_codes() {
    // File:line:col alongside real host:port must extract only the real port.
    let rust_stack = base_ctx(
        "cargo run",
        "src/main.rs:42:5: Error: listen EADDRINUSE: address already in use 127.0.0.1:8080\n",
    );
    let rust_hint = diagnose_failure_hint(&rust_stack).expect("port conflict hint");
    assert!(rust_hint.contains("(port 8080)"), "hint={rust_hint}");
    assert!(
        rust_hint.contains("agyrs port-listeners 8080 --json"),
        "hint={rust_hint}"
    );

    // File:line:col without a real endpoint must fall back to generic PORT (never :120 or :10).
    let ts_stack = base_ctx(
        "node app.ts",
        "app.ts:120:10 Error: listen EADDRINUSE: address already in use\n",
    );
    let ts_hint = diagnose_failure_hint(&ts_stack).expect("port conflict hint");
    assert!(!ts_hint.contains("(port"), "hint={ts_hint}");
    assert!(
        ts_hint.contains("agyrs port-listeners PORT --json"),
        "hint={ts_hint}"
    );

    // Bracketed error codes `[err:10048]` and hex-like `[bad:10048]` must not be treated as ports.
    for msg in [
        "Error [err:10048] address already in use\n",
        "Error [bad:10048] EADDRINUSE at C:\\repo\\server.rs:99\n",
        "Error: bind ::1: address already in use\n",
    ] {
        let ctx = base_ctx("app.exe", msg);
        let hint = diagnose_failure_hint(&ctx).expect("port conflict hint");
        assert!(!hint.contains("(port"), "msg={msg:?}, hint={hint}");
        assert!(
            hint.contains("agyrs port-listeners PORT --json"),
            "msg={msg:?}, hint={hint}"
        );
    }

    // Valid endpoints (`localhost:`, `*:`, `0.0.0.0:`, `port N`, quoted bare `":8080"`) still match.
    for (msg, expected_port) in [
        (
            "src/main.rs:42:5: listen tcp localhost:5173: bind: address already in use\n",
            5173,
        ),
        ("src/main.rs:42:5: bind *:8080 EADDRINUSE\n", 8080),
        ("EADDRINUSE on port 8080 (at server.ts:12:4)\n", 8080),
        ("listen tcp \":8080\": address already in use\n", 8080),
        ("listen tcp 0.0.0.0:3000: address already in use\n", 3000),
    ] {
        let ctx = base_ctx("srv.exe", msg);
        let hint = diagnose_failure_hint(&ctx).expect("port conflict hint");
        assert!(
            hint.contains(&format!("(port {expected_port})")),
            "msg={msg:?}, hint={hint}"
        );
    }
}
