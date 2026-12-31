use super::*;
use crate::shared::win_path::is_msys_drive_path;
use uuid::Uuid;

fn sample_req(command: &str, cwd: Option<&str>) -> AdmissionRequest {
    AdmissionRequest {
        command: command.to_string(),
        native_args: None,
        runtime: Runtime::Bash,
        cwd: cwd.map(str::to_string),
        timeout_ms: None,
        run_in_background: false,
        interactive: false,
        audit_id: "audit-test-1".to_string(),
        batch_deadline: None,
        no_roots: false,
    }
}

#[tokio::test]
async fn enforces_cwd_required_for_omitted_and_relative_paths() {
    let ws = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: std::env::temp_dir(),
        fallback_reason: None,
        configured: false,
        cwd_required: true,
        warn_fallback: false,
        freshly_verified: false,
    });

    let omitted = admit_execution(
        &sample_req("echo ok", None),
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match omitted {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "CWD_REQUIRED");
            assert!(
                v["stderr"]
                    .as_str()
                    .unwrap()
                    .contains("AGYRS_SHELL_REQUIRE_CWD")
            );
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED"),
    }

    let relative = admit_execution(
        &sample_req("echo ok", Some("sub/dir")),
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match relative {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "CWD_REQUIRED");
            assert!(v["stderr"].as_str().unwrap().contains("sub/dir"));
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED for relative path"),
    }

    for (bad, expected_abs) in [("D:subdir", r"D:\subdir"), (r"c:foo\bar", r"C:\foo\bar")] {
        let out = admit_execution(
            &sample_req("echo ok", Some(bad)),
            &ws,
            &AuditTarget::Disabled,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await;
        match out {
            AdmissionOutcome::Rejected(v) => {
                assert_eq!(v["error_code"], "INVALID_CWD", "input={bad:?} out={v}");
                assert!(v["stderr"].as_str().unwrap().contains("drive-relative"));
                assert!(v["hint"].as_str().unwrap().contains(expected_abs));
            }
            AdmissionOutcome::Admitted(_) => panic!("expected INVALID_CWD for {bad:?}"),
        }
    }
}

#[tokio::test]
async fn handles_preflight_cancel_and_session_closed_immediately() {
    let ws = StaticWorkspaceProvider::new(std::env::temp_dir());

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let out_cancel = admit_execution(
        &sample_req("echo ok", None),
        &ws,
        &AuditTarget::Disabled,
        cancelled,
        CancellationToken::new(),
    )
    .await;
    match out_cancel {
        AdmissionOutcome::Rejected(v) => assert_eq!(v["error_code"], "EXEC_CANCELLED"),
        AdmissionOutcome::Admitted(_) => panic!("expected EXEC_CANCELLED"),
    }

    let closed = CancellationToken::new();
    closed.cancel();
    let req = sample_req("echo ok", None);
    let out_close = admit_execution(
        &req,
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        closed,
    )
    .await;
    match out_close {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "SERVER_CLOSED");
        }
        AdmissionOutcome::Admitted(_) => panic!("expected SERVER_CLOSED"),
    }
}

#[tokio::test]
async fn background_admission_rejects_missing_cwd_and_writes_audit() {
    let audit_path =
        std::env::temp_dir().join(format!("agyrs-admit-audit-{}.jsonl", Uuid::new_v4()));
    let missing = std::env::temp_dir().join(format!("agyrs-no-such-dir-{}", Uuid::new_v4()));
    let ws = StaticWorkspaceProvider::new(std::env::temp_dir());

    let mut req = sample_req("echo hi", Some(&missing.to_string_lossy()));
    req.run_in_background = true;

    let out = admit_execution(
        &req,
        &ws,
        &AuditTarget::Path(audit_path.clone()),
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match out {
        AdmissionOutcome::Rejected(v) => {
            // On machines with Git Bash this hits INVALID_CWD; without Git Bash it hits BASH_NOT_FOUND.
            let code = v["error_code"].as_str().unwrap();
            assert!(
                code == "INVALID_CWD" || code == "BASH_NOT_FOUND",
                "unexpected error_code: {code}"
            );
        }
        AdmissionOutcome::Admitted(_) => panic!("missing background cwd must be rejected"),
    }
    flush_session_audits().await;
    let content = std::fs::read_to_string(&audit_path).unwrap_or_default();
    assert!(content.contains("audit-test-1"));
    let _ = std::fs::remove_file(&audit_path);
}

#[test]
fn msys_drive_path_check_handles_non_ascii_utf8_boundaries() {
    assert!(is_msys_drive_path("/d/项目名"));
    assert!(is_msys_drive_path("/c/中文目录/测试"));
    assert!(is_msys_drive_path("/cygdrive/d/项目名"));
    assert!(is_msys_drive_path("/CYGDRIVE/d/项目名"));
    assert!(!is_msys_drive_path("/a中文路径"));
    assert!(!is_msys_drive_path("/测试路径/子目录"));
}

#[tokio::test]
async fn cwd_verified_propagates_only_for_freshly_verified_local_omitted_cwd() {
    let temp_dir = std::env::temp_dir();
    let temp_str = temp_dir.to_string_lossy().into_owned();
    let verified_ws = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: temp_dir.clone(),
        fallback_reason: None,
        configured: false,
        cwd_required: false,
        warn_fallback: false,
        freshly_verified: true,
    });
    let unverified_ws = StaticWorkspaceProvider::new(temp_dir);
    let network_ws = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: PathBuf::from(r"\\server\share\repo"),
        fallback_reason: None,
        configured: false,
        cwd_required: false,
        warn_fallback: false,
        freshly_verified: true,
    });

    let first = admit_execution(
        &sample_req("echo ok", None),
        &verified_ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    let omitted_launch = match first {
        AdmissionOutcome::Admitted(launch) => launch,
        AdmissionOutcome::Rejected(v) if v["error_code"] == "BASH_NOT_FOUND" => {
            let _ = crate::shared::require_env_test(
                "admission_tests: Git Bash unavailable (BASH_NOT_FOUND)",
            );
            return;
        }
        AdmissionOutcome::Rejected(v) => panic!("unexpected rejection: {v}"),
    };
    assert!(omitted_launch.cwd_verified);

    let cases: [(&str, Option<&str>, &StaticWorkspaceProvider, bool, bool); 6] = [
        ("blank cwd", Some("   "), &verified_ws, false, true),
        ("relative cwd", Some("sub"), &verified_ws, false, false),
        (
            "explicit absolute cwd",
            Some(temp_str.as_str()),
            &verified_ws,
            false,
            false,
        ),
        ("unverified provider", None, &unverified_ws, false, false),
        ("network workspace root", None, &network_ws, false, false),
        (
            "background check verifies cwd",
            None,
            &unverified_ws,
            true,
            true,
        ),
    ];

    for (label, cwd, provider, bg, expected_verified) in cases {
        let mut req = sample_req("echo ok", cwd);
        req.run_in_background = bg;
        let out = admit_execution(
            &req,
            provider,
            &AuditTarget::Disabled,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await;
        match out {
            AdmissionOutcome::Admitted(launch) => {
                assert_eq!(launch.cwd_verified, expected_verified, "case: {label}");
            }
            AdmissionOutcome::Rejected(v) => panic!("unexpected rejection for {label}: {v}"),
        }
    }
}

#[tokio::test]
async fn pwsh_admission_probes_real_python_and_demotes_windowsapps_on_path() {
    let host_path = effective_process_path(false);
    if !has_windowsapps_on_path(&host_path) {
        let _ = crate::shared::require_env_test(
            "admission_tests: Microsoft\\WindowsApps not present on host PATH",
        );
        return;
    }
    let Ok(expected_py) =
        detect_python(false, Duration::from_secs(2), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test(
            "admission_tests: real Python unavailable for Pwsh WindowsApps demotion test",
        );
        return;
    };
    let expected_py_dir = expected_py
        .parent()
        .map(Path::to_path_buf)
        .expect("python exe has parent dir");

    let ws = StaticWorkspaceProvider::new(std::env::temp_dir());
    let mut req = sample_req("python --version", None);
    req.runtime = Runtime::Pwsh;

    let out = admit_execution(
        &req,
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    let launch = match out {
        AdmissionOutcome::Admitted(launch) => launch,
        AdmissionOutcome::Rejected(v) if v["error_code"] == "PWSH_NOT_FOUND" => {
            let _ = crate::shared::require_env_test(
                "admission_tests: PowerShell 7 unavailable (PWSH_NOT_FOUND)",
            );
            return;
        }
        AdmissionOutcome::Rejected(v) => panic!("unexpected Pwsh admission rejection: {v}"),
    };

    assert_eq!(launch.known_python_dir.as_ref(), Some(&expected_py_dir));

    let path_val = launch
        .env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.as_str())
        .expect("launch.env must contain PATH");
    let norm = |s: &str| {
        s.trim()
            .trim_matches('"')
            .trim()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    let expected_norm = norm(&expected_py_dir.to_string_lossy());
    let entries: Vec<&str> = path_val
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let py_pos = entries
        .iter()
        .position(|e| norm(e) == expected_norm)
        .expect("real Python directory must appear in launch.env PATH");
    let wa_pos = entries
        .iter()
        .position(|e| has_windowsapps_on_path(e))
        .expect("WindowsApps directory must appear in launch.env PATH");
    assert!(
        py_pos < wa_pos,
        "expected real Python dir ({}) before WindowsApps ({}) in PATH: {path_val}",
        expected_py_dir.display(),
        entries[wa_pos]
    );
}

#[tokio::test]
async fn admit_execution_with_policy_blocks_high_risk_and_allows_quoted_echo() {
    let base = std::env::temp_dir().join(format!("agyrs-admit-pol-{}", uuid::Uuid::new_v4()));
    let ro = base.join("ro");
    std::fs::create_dir_all(&ro).expect("mkdir ro");
    let ws = StaticWorkspaceProvider::new(base.clone());

    for cmd in [
        "git clean -fd",
        "echo evil > ro/secret.txt",
        "pwsh -ExecutionPolicy Bypass -Command 'git push origin main'",
        "pwsh -EncodedCommand not-valid-base64!!!",
    ] {
        let req = sample_req(cmd, None);
        let out = super::admit_execution_with_policy(
            &req,
            &ws,
            &AuditTarget::Disabled,
            std::slice::from_ref(&ro),
            HostKind::Antigravity,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await;
        match out {
            AdmissionOutcome::Rejected(val) => {
                assert_eq!(val["error_code"], "HOST_APPROVAL_REQUIRED", "{val}");
                let hint = val["hint"].as_str().unwrap_or("");
                assert!(hint.contains("Blocked high-risk command"), "{hint}");
                assert!(hint.contains("run_command"), "{hint}");
            }
            AdmissionOutcome::Admitted(_) => panic!("expected HOST_APPROVAL_REQUIRED for {cmd}"),
        }
    }

    let safe = sample_req("echo \"git push\"", None);
    let safe_out = super::admit_execution_with_policy(
        &safe,
        &ws,
        &AuditTarget::Disabled,
        std::slice::from_ref(&ro),
        HostKind::Antigravity,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    if let AdmissionOutcome::Rejected(val) = safe_out {
        assert_ne!(val["error_code"], "HOST_APPROVAL_REQUIRED", "{val}");
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn ambiguous_reason_overrides_omitted_cwd_stderr_without_changing_other_cases() {
    let reason = "Multiple workspaces are active on this shared MCP server (D:\\a, D:\\b); pass an explicit absolute 'cwd'.";
    let ws = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: std::env::temp_dir(),
        fallback_reason: Some(reason.to_string()),
        configured: false,
        cwd_required: true,
        warn_fallback: false,
        freshly_verified: false,
    });

    let omitted = admit_execution(
        &sample_req("echo ok", None),
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match omitted {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "CWD_REQUIRED");
            assert_eq!(v["stderr"], reason);
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED"),
    }

    let relative = admit_execution(
        &sample_req("echo ok", Some("rel/sub")),
        &ws,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match relative {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "CWD_REQUIRED");
            assert_eq!(
                v["stderr"],
                "The supplied cwd requires a workspace base: rel/sub"
            );
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED"),
    }

    let ws_require_cwd = StaticWorkspaceProvider::with_default(WorkspaceDefault {
        path: std::env::temp_dir(),
        fallback_reason: Some("The client supplied no workspace roots.".to_string()),
        configured: false,
        cwd_required: true,
        warn_fallback: false,
        freshly_verified: false,
    });
    let req_cwd_out = admit_execution(
        &sample_req("echo ok", None),
        &ws_require_cwd,
        &AuditTarget::Disabled,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match req_cwd_out {
        AdmissionOutcome::Rejected(v) => {
            assert_eq!(v["error_code"], "CWD_REQUIRED");
            assert_eq!(
                v["stderr"],
                "No client workspace root is available and AGYRS_SHELL_REQUIRE_CWD=1 requires an explicit cwd."
            );
        }
        AdmissionOutcome::Admitted(_) => panic!("expected CWD_REQUIRED"),
    }
}

#[test]
fn policy_blocks_wsl_python_and_inline_interpreter_bypasses_while_allowing_safe_scripts() {
    let base = std::env::temp_dir().join(format!("agyrs-pol-inline-{}", Uuid::new_v4()));
    let ro = base.join("ro");
    std::fs::create_dir_all(&ro).expect("mkdir ro");
    let ro_slice = std::slice::from_ref(&ro);

    // 1. WSL execution blocked across casings, .exe suffix, and flags.
    for (cmd, rt) in [
        ("wsl git push", Runtime::Bash),
        ("WSL.EXE -d Ubuntu -e git status", Runtime::Pwsh),
        (
            r"C:\Windows\System32\wsl.exe --exec rm -rf /",
            Runtime::Bash,
        ),
        ("wsl --list --exec git status", Runtime::Bash),
        ("env wsl git status", Runtime::Bash),
    ] {
        let Err(err) = policy::check_command_policy(cmd, rt, &base, ro_slice) else {
            panic!("expected wsl block for {cmd}");
        };
        assert!(err.contains("wsl"), "unexpected err for {cmd}: {err}");
    }
    assert!(
        policy::check_native_policy("wsl.exe", &["git".into(), "push".into()], &base, ro_slice)
            .is_err()
    );

    assert!(policy::check_command_policy("wsl --list", Runtime::Bash, &base, ro_slice).is_ok());

    // 2. Runtime::Python high-risk vs benign scripts.
    for blocked in [
        "import subprocess; subprocess.run(['git', 'push'])",
        "import os; os.system('git push')",
        "import os; os.popen('whoami')",
        "import os; os.execvp('git', ['git', 'push'])",
        "import os; os.spawnl(os.P_WAIT, '/bin/sh')",
        "import pty; pty.spawn('/bin/bash')",
        "import shutil; shutil.rmtree('build')",
        "import os; os.remove('ro/file.txt')",
        "import os; os.remove('../file.txt')",
        "import os; os.unlink('file.txt')",
        "import os; os.rmdir('empty')",
        "from pathlib import Path; Path('file.txt').unlink()",
        "from pathlib import Path; Path('ro/secret.txt').write_text('evil')",
        "open('ro/secret.txt', 'w').write('evil')",
        "open(os.path.join('ro', 'secret.txt'), 'w').write('evil')",
        "open('~/.ssh/authorized_keys', 'a').write('ssh-ed25519 key')",
        "open('.git/hooks/pre-commit', 'w').write('#!/bin/sh')",
        "import os; print(os.environ['ANTIGRAVITY_SESSION'])",
    ] {
        assert!(
            policy::check_command_policy(blocked, Runtime::Python, &base, ro_slice).is_err(),
            "expected Runtime::Python block for: {blocked}"
        );
    }
    for allowed in [
        "print('hello world')",
        "import json, sys; print(json.dumps({'ok': True}))",
        "import os, time; print(os.getpid(), flush=True); time.sleep(0.01)",
        "print(open('ro/readme.txt', 'r').read())",
        "open('scratch.txt', 'w').write('ok')",
        "import os; os.remove('file.txt')",
    ] {
        assert!(
            policy::check_command_policy(allowed, Runtime::Python, &base, ro_slice).is_ok(),
            "unexpected Runtime::Python block for: {allowed}"
        );
    }

    // 3. Native argv python.exe -c dangerous vs benign (compatibility with service_tests.rs).
    for dangerous_script in [
        "import subprocess; subprocess.run(['git', 'push'])",
        "import shutil; shutil.rmtree('build')",
        "import os; print(os.environ['ANTIGRAVITY_TOKEN'])",
        "from pathlib import Path; Path('ro/secret.txt').write_text('x')",
    ] {
        assert!(
            policy::check_native_policy(
                r"C:\Python312\python.exe",
                &["-c".into(), dangerous_script.into()],
                &base,
                ro_slice,
            )
            .is_err(),
            "expected native python.exe -c block for: {dangerous_script}"
        );
    }
    assert!(
        policy::check_native_policy(
            r"C:\Python312\python.exe",
            &[
                "-c".into(),
                "import json, sys; print(json.dumps(sys.argv[1:]))".into(),
                "a b".into(),
                "|;$*%".into(),
            ],
            &base,
            ro_slice,
        )
        .is_ok()
    );

    // 4. Shell inline script interpreters (python3/py/node/deno/bun/ruby/perl/php).
    for blocked in [
        "python3 -c \"import os; os.system('git push')\"",
        "py -3 -X utf8 -c \"import subprocess; subprocess.call(['id'])\"",
        "node -e \"require('child_process').execSync('git push')\"",
        "node --eval=\"require('fs').rmSync('dist', {recursive: true, force: true})\"",
        "node -p \"require('fs').unlinkSync('x')\"",
        "deno eval \"new Deno.Command('git', {args:['push']}).outputSync()\"",
        "bun -e \"Bun.spawn(['git', 'push'])\"",
        "ruby -e 'require \"open3\"; Open3.capture2(\"git push\")'",
        "ruby -e 'Kernel.exec(\"git push\")'",
        "perl -e 'system(\"git push\")'",
        "php -r 'shell_exec(\"git push\");'",
        "php -r 'proc_open(\"git push\", [], $p);'",
        "php -r 'passthru(\"git push\");'",
    ] {
        assert!(
            policy::check_command_policy(blocked, Runtime::Bash, &base, ro_slice).is_err(),
            "expected inline interpreter block for: {blocked}"
        );
    }
    for allowed in [
        "python -c \"import json, sys; print(json.dumps(sys.argv[1:]))\" foo bar",
        "python3 -c \"print('ok')\"",
        "node -e \"console.log(1 + 2)\"",
        "node -e \"process.exit(0)\"",
        "deno eval \"console.log('ok')\"",
        "bun -e \"console.log('ok')\"",
        "ruby -e 'puts 1 + 2'",
        "perl -e 'print \"ok\\n\"'",
        "php -r 'echo 1 + 2;'",
    ] {
        assert!(
            policy::check_command_policy(allowed, Runtime::Bash, &base, ro_slice).is_ok(),
            "unexpected inline interpreter block for: {allowed}"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn policy_blocks_bash_positional_git_config_ripgrep_pre_wrappers_and_antigravity_env() {
    let cwd = std::env::temp_dir();

    // 1. bash -c quoted positional parameters & eval.
    for blocked in [
        "bash -c 'git \"$1\"' _ push",
        "bash -c 'git \"${1}\"' _ push",
        "bash -c 'git \"$@\"' _ push origin main",
        "bash -c 'git $@' _ push origin main",
        "bash -c '\"$1\" \"$2\"' _ git push",
        "bash -c 'eval \"$1\"' _ \"rm -rf ~/.ssh\"",
        "bash -c 'a=$1; git \"$a\"' _ push",
        "bash -c 'shift; git \"$1\"' _ noop push",
        "eval \"git push\"",
    ] {
        assert!(
            policy::check_command_policy(blocked, Runtime::Bash, &cwd, &[]).is_err(),
            "expected positional/eval block for: {blocked}"
        );
    }
    for allowed in [
        "bash -c 'echo ok' _ arg1",
        "bash -c 'echo \"$1\"' _ hello",
        "bash -c 'git \"$1\"' _ status",
    ] {
        assert!(
            policy::check_command_policy(allowed, Runtime::Bash, &cwd, &[]).is_ok(),
            "unexpected positional block for: {allowed}"
        );
    }

    // 2. git -c / --config-env / --exec-path (both shell and native argv).
    for blocked in [
        "git -c alias.p=push p",
        "git -calias.p=push p",
        "git -c core.fsmonitor=evil.exe status",
        "git -c CORE.SSHCOMMAND=evil fetch",
        "git -c core.hooksPath=/tmp/hooks commit -m x",
        "git -c core.editor=evil commit",
        "git -c core.pager=evil log",
        "git -c diff.external=evil diff",
        "git -c credential.helper=!evil fetch",
        "git -c gpg.program=evil log",
        "git -c diff.x.textconv=evil diff",
        "git -c filter.x.smudge=evil checkout",
        "git -c filter.x.clean=evil add .",
        "git -c filter.x.process=evil status",
        "git -c remote.origin.uploadpack=evil fetch",
        "git -c remote.origin.receivepack=evil status",
        "git --config-env=core.fsmonitor=MY_VAR status",
        "git --config-env alias.p=MY_VAR p",
        "git --exec-path=/evil/bin status",
        "git --exec-path status",
    ] {
        assert!(
            policy::check_command_policy(blocked, Runtime::Bash, &cwd, &[]).is_err(),
            "expected git config/exec-path block for: {blocked}"
        );
    }
    for (prog, args) in [
        ("git.exe", vec!["-c", "alias.p=push", "p"]),
        ("git.exe", vec!["-c", "core.fsmonitor=evil.exe", "status"]),
        (
            "git.exe",
            vec!["--config-env=core.sshCommand=EVIL", "fetch"],
        ),
        ("git.exe", vec!["--exec-path=/evil", "status"]),
    ] {
        let owned: Vec<String> = args.into_iter().map(str::to_owned).collect();
        assert!(
            policy::check_native_policy(prog, &owned, &cwd, &[]).is_err(),
            "expected native git block for: {owned:?}"
        );
    }
    for allowed in [
        "git -c user.name=alice status",
        "git -c color.ui=never log -n 1",
    ] {
        assert!(
            policy::check_command_policy(allowed, Runtime::Bash, &cwd, &[]).is_ok(),
            "unexpected git -c block for: {allowed}"
        );
    }

    // 3. ripgrep --pre / --pre-glob.
    for blocked in [
        "rg --pre=\"git push\" foo",
        "rg --pre sh foo",
        "rg --pre-glob=\"*.txt\" foo",
        "ripgrep --pre=evil foo",
    ] {
        let Err(err) = policy::check_command_policy(blocked, Runtime::Bash, &cwd, &[]) else {
            panic!("expected rg --pre block for: {blocked}");
        };
        assert!(err.contains("--pre"), "unexpected err: {err}");
    }
    assert!(
        policy::check_native_policy(
            "rg.exe",
            &["--pre=git push".into(), "foo".into()],
            &cwd,
            &[],
        )
        .is_err()
    );
    assert!(policy::check_command_policy("rg \"git push\" src/", Runtime::Bash, &cwd, &[]).is_ok());
    assert!(policy::check_command_policy("rg -- --pre src/", Runtime::Bash, &cwd, &[]).is_ok());

    // 4. Expanded WRAPPERS.
    for blocked in [
        "xargs -n 1 git push",
        "xargs -0 -r -I {} rm -rf {}",
        "xargs -0n 1 git push",
        "xargs --max-args 1 git reset --hard",
        "timeout 5 git push",
        "timeout -s KILL -k 2s 10s rm -rf dist",
        "timeout 0.5m git clean -fd",
        "stdbuf -o L rm -rf ~/.ssh",
        "stdbuf --output=L git push",
        "sudo git status",
        "doas ls",
        "env sudo echo ok",
        "chrt -f 50 git push",
        "chrt -T 1000 -P 2000 0 rm -rf build",
        "taskset -c 0,1 git push",
        "taskset 0x1 rm -rf build",
        "taskset --cpu-list=0,1 git push",
        "ionice -c 2 -n 7 git push",
        "ionice -c3 rm -rf build",
    ] {
        assert!(
            policy::check_command_policy(blocked, Runtime::Bash, &cwd, &[]).is_err(),
            "expected wrapper bypass block for: {blocked}"
        );
    }
    for allowed in [
        "timeout 5 echo ok",
        "stdbuf -o L echo ok",
        "xargs -n 1 echo",
        "taskset -c 0 git status",
        "ionice -c 3 git status",
    ] {
        assert!(
            policy::check_command_policy(allowed, Runtime::Bash, &cwd, &[]).is_ok(),
            "unexpected wrapper block for: {allowed}"
        );
    }

    // 5. ANTIGRAVITY_* host token blocking vs .antigravityignore / path exemptions.
    let encoded_ag = crate::exec::encode_pwsh_utf16le_base64("Write-Output $env:ANTIGRAVITY_TOKEN");
    for (blocked, rt) in [
        ("echo $ANTIGRAVITY_SESSION", Runtime::Bash),
        ("printenv ANTIGRAVITY_TOKEN", Runtime::Bash),
        ("cmd /c echo %ANTIGRAVITY_API_KEY%", Runtime::Bash),
        ("Write-Output $env:ANTIGRAVITY_FOO", Runtime::Pwsh),
        (
            "node -e \"console.log(process.env.ANTIGRAVITY_TOKEN)\"",
            Runtime::Bash,
        ),
        (&format!("pwsh -ec {encoded_ag}"), Runtime::Pwsh),
    ] {
        let Err(err) = policy::check_command_policy(blocked, rt, &cwd, &[]) else {
            panic!("expected ANTIGRAVITY_* block for: {blocked}");
        };
        assert!(err.contains("ANTIGRAVITY_*"), "unexpected err: {err}");
    }
    for (allowed, rt) in [
        ("cat .antigravityignore", Runtime::Bash),
        ("rg pattern .antigravityignore", Runtime::Bash),
        (r"ls C:\Users\demo\.gemini\antigravity\brain", Runtime::Bash),
        ("cat ./antigravity_notes/a.txt", Runtime::Bash),
        (r"cat C:\work\antigravity_notes\a.txt", Runtime::Pwsh),
        ("echo .antigravity_cache", Runtime::Bash),
    ] {
        assert!(
            policy::check_command_policy(allowed, rt, &cwd, &[]).is_ok(),
            "unexpected ANTIGRAVITY_* false positive for: {allowed}"
        );
    }
}

#[tokio::test]
async fn admit_execution_with_policy_enforces_python_and_antigravity_gate() {
    let base = std::env::temp_dir().join(format!("agyrs-admit-p0-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&base).expect("mkdir base");
    let ws = StaticWorkspaceProvider::new(base.clone());

    let mut py_bad = sample_req("import os; os.system('git push')", None);
    py_bad.runtime = Runtime::Python;
    let out_py = super::admit_execution_with_policy(
        &py_bad,
        &ws,
        &AuditTarget::Disabled,
        &[],
        HostKind::Antigravity,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match out_py {
        AdmissionOutcome::Rejected(val) => {
            assert_eq!(val["error_code"], "HOST_APPROVAL_REQUIRED", "{val}");
            assert!(val["hint"].as_str().unwrap().contains("run_command"));
        }
        AdmissionOutcome::Admitted(_) => {
            panic!("expected HOST_APPROVAL_REQUIRED for Runtime::Python")
        }
    }

    let ag_bad = sample_req("echo $ANTIGRAVITY_SESSION", None);
    let out_ag = super::admit_execution_with_policy(
        &ag_bad,
        &ws,
        &AuditTarget::Disabled,
        &[],
        HostKind::Generic,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await;
    match out_ag {
        AdmissionOutcome::Rejected(val) => {
            assert_eq!(val["error_code"], "HOST_APPROVAL_REQUIRED", "{val}");
            assert!(
                val["hint"]
                    .as_str()
                    .unwrap()
                    .ends_with("Use the host approval flow.")
            );
        }
        AdmissionOutcome::Admitted(_) => {
            panic!("expected HOST_APPROVAL_REQUIRED for ANTIGRAVITY_SESSION")
        }
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn policy_blocks_reviewer_hardening_bypasses_and_avoids_false_positives() {
    let base = std::env::temp_dir().join(format!("agyrs-policy-hardening-{}", Uuid::new_v4()));
    let ro = base.join("ro");
    std::fs::create_dir_all(&ro).expect("mkdir ro");
    let ro_slice = std::slice::from_ref(&ro);

    // 1. POSIX ${N...} parameter modifier bypasses (Must-Fix #1).
    for cmd in [
        r#"bash -c 'git "${1:+push}"' _ anything"#,
        r#"bash -c 'git "${1+push}"' _ anything"#,
        r#"bash -c 'git "${1:-push}"' _ """#,
        r#"bash -c 'git "${1#x}"' _ xpush"#,
        r#"bash -c 'git "${1/a/u}"' _ pash"#,
        r#"bash -c 'git "${1:-${2}}"' _ "" push"#,
        r#"bash -c 'git "${@:1}"' _ push"#,
    ] {
        assert!(
            policy::check_command_policy(cmd, Runtime::Bash, &base, ro_slice).is_err(),
            "expected POSIX parameter modifier block for: {cmd}"
        );
    }

    // 2. Wrapper flag swallowing bypasses (Must-Fix #2).
    for cmd in [
        "xargs --replace git push",
        "xargs --eof git push",
        "taskset -c0,1 git push",
        "taskset -ac0,1 git push",
        "taskset -c 0,1 git push",
        "taskset --cpu-list 0,1 git push",
        r#"env -iS "git push""#,
        r#"env -0S "rm -rf ~/.ssh""#,
    ] {
        assert!(
            policy::check_command_policy(cmd, Runtime::Bash, &base, ro_slice).is_err(),
            "expected wrapper bypass block for: {cmd}"
        );
    }

    // 3. git clone/submodule subcommand config & upload-pack bypasses (Should-Fix #5).
    for cmd in [
        "git clone -c core.sshCommand=evil https://example.com/repo.git",
        "git clone --config core.fsmonitor=evil https://example.com/repo.git",
        "git clone --config=core.editor=evil https://example.com/repo.git",
        "git clone --upload-pack=evil https://example.com/repo.git",
        "git clone -u evil https://example.com/repo.git",
        "git submodule -c core.hooksPath=evil update",
    ] {
        assert!(
            policy::check_command_policy(cmd, Runtime::Bash, &base, ro_slice).is_err(),
            "expected git subcommand config block for: {cmd}"
        );
    }

    // 4. pwsh -CommandWithArgs $args[0] & node --input-type module -e (Nit #1 & #2).
    for (cmd, rt) in [
        ("pwsh -CommandWithArgs 'git $args[0]' push", Runtime::Pwsh),
        (
            r#"node --input-type module -e "import { execSync } from 'child_process'; execSync('git push')""#,
            Runtime::Bash,
        ),
    ] {
        assert!(
            policy::check_command_policy(cmd, rt, &base, ro_slice).is_err(),
            "expected subshell/node bypass block for: {cmd}"
        );
    }

    // 5. Read-only inline scripts must not false-positive on str.replace, Ruby %x, or separate open() + 'w' (Should-Fix #4 & #6).
    for (cmd, rt) in [
        (
            r#"python -c "print(open('ro/readme.txt').read().replace('a', 'b'))""#,
            Runtime::Bash,
        ),
        (
            r#"node -e "console.log(require('fs').readFileSync('ro/readme.txt','utf8').replace(/a/g,'b'))""#,
            Runtime::Bash,
        ),
        (
            r#"python -c "print('.git/HEAD'.replace('/', '_'))""#,
            Runtime::Bash,
        ),
        (
            r#"python -c "open('ro/a.txt').read(); print(1, 'w')""#,
            Runtime::Bash,
        ),
        (r#"print("%x(1)" % 255)"#, Runtime::Python),
        ("val = 10%x/2", Runtime::Python),
    ] {
        assert!(
            policy::check_command_policy(cmd, rt, &base, ro_slice).is_ok(),
            "unexpected false positive for: {cmd}"
        );
    }
    // Ruby %x and Path(...).replace remain blocked.
    assert!(
        policy::check_command_policy(r#"ruby -e '%x(git push)'"#, Runtime::Bash, &base, ro_slice)
            .is_err()
    );
    assert!(
        policy::check_command_policy(
            "from pathlib import Path; Path('tmp').replace('ro/secret.txt')",
            Runtime::Python,
            &base,
            ro_slice
        )
        .is_err()
    );

    let _ = std::fs::remove_dir_all(&base);
}
