use super::*;
use crate::exec::encode_pwsh_utf16le_base64;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use uuid::Uuid;

#[test]
fn protects_configuration_and_bulk_operations_but_allows_inspection() {
    let cwd = std::env::temp_dir();
    for command in [
        "iex 'Write-Output test'",
        "Write-Output example | Invoke-Expression",
        "Set-Content -Path nested/.GIT/config -Value test",
        "Set-Content -Path ~/.codex/config.toml -Value test",
    ] {
        assert!(check_command_policy(command, Runtime::Pwsh, &cwd, &[]).is_err());
    }
    for command in [
        "echo test > .git/config",
        "echo test > ~/.aws/config",
        "echo test > ~/.npmrc",
        "echo test > ~/.cargo/credentials.toml",
        "git config --global user.name example",
        "git config set --system user.name example",
        "git config --global --unset user.name",
        "git branch -D example",
        "git stash drop",
        "git stash clear",
        "git checkout -- .",
        "git restore .",
        "find . -delete",
        "find . -execdir rm {} +",
    ] {
        assert!(
            check_command_policy(command, Runtime::Bash, &cwd, &[]).is_err(),
            "{command}"
        );
    }
    for command in [
        "git config --system --list",
        "git config --global user.name",
        "git config get --global user.name",
        "git config --show-origin --get user.name",
        "git config -f .gitmodules --get-regexp path",
        "git config get --default=auto color.ui",
        "git stash list",
        "git restore --staged .",
        "echo test > .gitignore",
        "find . -exec echo {} +",
    ] {
        assert!(
            check_command_policy(command, Runtime::Bash, &cwd, &[]).is_ok(),
            "{command}"
        );
    }
}

#[test]
fn blocks_git_destructive_commands_with_leading_flags_and_allows_safe_subcommands() {
    let cwd = std::env::temp_dir();
    for blocked in [
        "git push origin main",
        "git -C D:\\repo -c user.name=a --no-pager -P push",
        "git --git-dir=/tmp/.git reset --hard HEAD~1",
        "git clean -fdx",
        "git clean --force",
        "git filter-branch --all",
        "git filter-repo --force",
        "echo ok && git push",
        "bash -c 'git push'",
    ] {
        assert!(
            check_command_policy(blocked, Runtime::Bash, &cwd, &[]).is_err(),
            "expected block for: {blocked}"
        );
    }
    for allowed in [
        "git status",
        "git reset --soft HEAD~1",
        "git clean -n",
        "git commit -m \"fix git push and rm -rf\"",
        "echo \"git push\"",
        "printf '%s\\n' 'git reset --hard'",
        "rg \"rm -rf\" src/",
        "grep -rn \"git push\" .",
        "Select-String -Pattern \"git push\" -Path README.md",
        "# git push\necho clean",
    ] {
        assert!(
            check_command_policy(allowed, Runtime::Bash, &cwd, &[]).is_ok(),
            "unexpected block for: {allowed}"
        );
    }
}

#[test]
fn blocks_recursive_forced_deletes_disk_ops_and_system_publish_commands() {
    let cwd = std::env::temp_dir();
    for (cmd, rt) in [
        ("rm -rf build", Runtime::Bash),
        ("rm -fr build", Runtime::Bash),
        ("rm -r -f build", Runtime::Bash),
        ("rm --recursive --force build", Runtime::Bash),
        ("Remove-Item dist -Recurse -Force", Runtime::Pwsh),
        ("ri dist -Force -Recurse", Runtime::Pwsh),
        ("rmdir /s /q dist", Runtime::Bash),
        ("rd /S /Q dist", Runtime::Pwsh),
        ("del /s *.tmp", Runtime::Bash),
        ("cmd /c \"rmdir /s /q dist\"", Runtime::Bash),
        ("shred secret.bin", Runtime::Bash),
        ("mkfs.ext4 /dev/sdb1", Runtime::Bash),
        ("diskpart", Runtime::Pwsh),
        ("format D: /y", Runtime::Pwsh),
        ("reg delete HKCU\\Software\\Foo", Runtime::Pwsh),
        ("reg add HKCU\\Software\\Foo", Runtime::Bash),
        ("bcdedit /set test", Runtime::Bash),
        ("shutdown /s /t 0", Runtime::Bash),
        ("Stop-Computer -Force", Runtime::Pwsh),
        ("Restart-Computer", Runtime::Pwsh),
        ("sc delete MySvc", Runtime::Bash),
        ("npm publish", Runtime::Bash),
        ("npm --workspace pkg publish", Runtime::Bash),
        ("npm --registry https://example.org publish", Runtime::Bash),
        (
            "cargo +stable --manifest-path pkg/Cargo.toml publish",
            Runtime::Bash,
        ),
        ("cargo publish", Runtime::Bash),
        ("twine upload dist/*", Runtime::Bash),
        ("gh repo delete org/repo --yes", Runtime::Bash),
        ("gh release delete v1.0", Runtime::Bash),
    ] {
        assert!(
            check_command_policy(cmd, rt, &cwd, &[]).is_err(),
            "expected block for ({rt:?}): {cmd}"
        );
    }
    for (cmd, rt) in [
        ("rm -f single.txt", Runtime::Bash),
        ("rm -r nonforced", Runtime::Bash),
        ("reg query HKCU\\Software", Runtime::Bash),
        ("sc query MySvc", Runtime::Bash),
        ("npm test", Runtime::Bash),
        ("npm --workspace pkg run publish", Runtime::Bash),
        ("cargo test publish", Runtime::Bash),
        ("echo 'ok>readonly/out.txt'", Runtime::Bash),
        ("cargo test", Runtime::Bash),
        ("gh repo view", Runtime::Bash),
        ("echo \"Stop-Computer && npm publish\"", Runtime::Pwsh),
        ("Select-String \"cargo publish\" Cargo.toml", Runtime::Pwsh),
    ] {
        assert!(
            check_command_policy(cmd, rt, &cwd, &[]).is_ok(),
            "unexpected block for ({rt:?}): {cmd}"
        );
    }
}

#[test]
fn blocks_writes_and_redirects_to_read_only_dirs_and_sensitive_paths() {
    let base = std::env::temp_dir().join(format!("agyrs-policy-ro-{}", Uuid::new_v4()));
    let ro = base.join("readonly");
    let rw = base.join("writable");
    std::fs::create_dir_all(&ro).expect("mkdir ro");
    std::fs::create_dir_all(&rw).expect("mkdir rw");

    for (cmd, rt) in [
        ("echo evil > ~/.ssh/authorized_keys", Runtime::Bash),
        ("echo bad >> ~/.gitconfig", Runtime::Bash),
        (
            "Set-Content -Path %USERPROFILE%\\.gemini\\config\\x.json -Value '{}'",
            Runtime::Pwsh,
        ),
        (
            "Out-File -FilePath ~/.gemini/config/settings.json",
            Runtime::Pwsh,
        ),
        ("echo ok > readonly/out.txt", Runtime::Bash),
        ("echo ok>readonly/out.txt", Runtime::Bash),
        ("echo 'ok'>>readonly/out.txt", Runtime::Bash),
        ("cp writable/a.txt readonly/a.txt", Runtime::Bash),
        ("mv readonly/a.txt writable/a.txt", Runtime::Bash),
        ("rm readonly/a.txt", Runtime::Bash),
        ("Remove-Item -Path readonly\\a.txt", Runtime::Pwsh),
    ] {
        assert!(
            check_command_policy(cmd, rt, &base, std::slice::from_ref(&ro)).is_err(),
            "expected block for protected target: {cmd}"
        );
    }
    for (cmd, rt) in [
        ("cat ~/.gitconfig", Runtime::Bash),
        ("cp readonly/a.txt writable/a.txt", Runtime::Bash),
        (
            "Set-Content -Path writable/note.txt -Value '~/.ssh/id_rsa'",
            Runtime::Pwsh,
        ),
        ("echo safe > writable/out.txt", Runtime::Bash),
        ("echo '~/.ssh/id_rsa'", Runtime::Bash),
    ] {
        assert!(
            check_command_policy(cmd, rt, &base, std::slice::from_ref(&ro)).is_ok(),
            "unexpected block for safe command: {cmd}"
        );
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn blocks_env_wrapper_subshell_grouping_and_pwsh_colon_path_bypasses() {
    let cwd = std::env::temp_dir();
    for (cmd, rt) in [
        ("env git push origin main", Runtime::Bash),
        ("exec git push origin main", Runtime::Bash),
        (
            "builtin exec nice -n 10 git push origin main",
            Runtime::Bash,
        ),
        ("env -S 'git push origin main'", Runtime::Bash),
        ("env --split-string='git push origin main'", Runtime::Bash),
        ("env FOO=1 git reset --hard", Runtime::Bash),
        ("env -u HOME rm -rf build", Runtime::Bash),
        ("(git push)", Runtime::Bash),
        ("$(git push)", Runtime::Bash),
        ("{git push}", Runtime::Bash),
        ("(git reset --hard)", Runtime::Bash),
        ("(rm --recursive --force build)", Runtime::Bash),
        ("(cargo publish)", Runtime::Bash),
        ("bash -c 'git push' _ arg1", Runtime::Bash),
        (
            "Set-Content -Path:~/.ssh/authorized_keys -Value x",
            Runtime::Pwsh,
        ),
        ("Remove-Item -LiteralPath:~/.gitconfig", Runtime::Pwsh),
        ("Copy-Item a.txt -Destination:~/.ssh/id_rsa", Runtime::Pwsh),
    ] {
        assert!(
            check_command_policy(cmd, rt, &cwd, &[]).is_err(),
            "expected bypass block for ({rt:?}): {cmd}"
        );
    }
    for (cmd, rt) in [
        ("echo ${HOME}", Runtime::Bash),
        ("echo ${HOME}/subdir", Runtime::Bash),
        ("find . -exec echo {} \\;", Runtime::Bash),
        ("git show HEAD^{commit}", Runtime::Bash),
        (
            "Set-Content -Path:safe_out.txt -Value '~/.ssh/id_rsa'",
            Runtime::Pwsh,
        ),
        ("bash -c 'echo ok' _ arg1", Runtime::Bash),
    ] {
        assert!(
            check_command_policy(cmd, rt, &cwd, &[]).is_ok(),
            "unexpected false positive for ({rt:?}): {cmd}"
        );
    }
}

#[test]
fn blocks_nested_pwsh_flags_and_command_abbreviations_while_allowing_safe_invocations() {
    let cwd = std::env::temp_dir();
    for runtime in [Runtime::Pwsh, Runtime::Bash] {
        for prefix in ["powershell", "powershell.exe -NoProfile", "powershell --"] {
            for command in [
                "git push origin main",
                "'git push origin main'",
                "'git' push origin main",
            ] {
                let input = format!("{prefix} {command}");
                assert!(
                    check_command_policy(&input, runtime, &cwd, &[]).is_err(),
                    "{input}"
                );
            }
            assert!(
                check_command_policy(&format!("{prefix} 'Write-Output ok'"), runtime, &cwd, &[])
                    .is_ok()
            );
        }
    }
    for (cmd, rt) in [
        (
            "pwsh -ExecutionPolicy Bypass -Command 'git push origin main'",
            Runtime::Pwsh,
        ),
        (
            r"pwsh -ep Bypass -WorkingDirectory C:\tmp -Co 'git push origin main'",
            Runtime::Pwsh,
        ),
        (
            r"pwsh -ep Bypass -wd C:\tmp -if Text -of Text -w Hidden -config MyEp -cu pipe -se settings.json -ConfigurationFile ep.pssc -SSHServerMode -NoProfile -NoLogo -NonInteractive -NoExit -Sta -Login -l -com 'git push origin main'",
            Runtime::Bash,
        ),
        (
            "pwsh -ConfigurationName MyEp -Command 'git push origin main'",
            Runtime::Pwsh,
        ),
        ("pwsh -Command:'git push origin main'", Runtime::Pwsh),
        ("pwsh -c:git push origin main", Runtime::Pwsh),
        ("pwsh -Command 'git' push origin main", Runtime::Pwsh),
        (
            "powershell -Version 5.1 -ep Bypass -Comman 'git reset --hard'",
            Runtime::Bash,
        ),
        (
            "powershell -NoProfile \"-1; git push origin main\"",
            Runtime::Bash,
        ),
        (
            "powershell -NoProfile '-foo; git push origin main'",
            Runtime::Pwsh,
        ),
        ("powershell / \"; git push origin main\"", Runtime::Bash),
        ("powershell \"/; git push origin main\"", Runtime::Bash),
        ("powershell -cu \"; git push origin main\"", Runtime::Bash),
        (
            "powershell -ConfigurationFile \"; git push origin main\"",
            Runtime::Bash,
        ),
        (
            "powershell -NoProfile -SettingsFile \"; git push origin main\"",
            Runtime::Bash,
        ),
        ("powershell -v \"1; git push origin main\"", Runtime::Bash),
        (
            "powershell -NoProfile -Version \"1; git push origin main\"",
            Runtime::Bash,
        ),
        (
            "echo 'git push origin main' | powershell -NoProfile -",
            Runtime::Bash,
        ),
        (
            "echo 'git push origin main' | powershell -c -",
            Runtime::Bash,
        ),
        (
            "echo 'git push origin main' | pwsh -NoProfile -",
            Runtime::Pwsh,
        ),
    ] {
        assert!(
            check_command_policy(cmd, rt, &cwd, &[]).is_err(),
            "expected pwsh nested block for ({rt:?}): {cmd}"
        );
    }

    for (cmd, rt) in [
        (
            "pwsh -ExecutionPolicy:Bypass -Command 'echo safe'",
            Runtime::Pwsh,
        ),
        (
            "pwsh -ep:Bypass -wd:C:\\tmp -of:Text -c 'echo safe'",
            Runtime::Pwsh,
        ),
        ("pwsh -config MyEp -Command 'echo safe'", Runtime::Pwsh),
        ("pwsh -Command:\"echo safe\"", Runtime::Pwsh),
        (
            "pwsh -ep Bypass -File safe_build.ps1 -e not-base64",
            Runtime::Pwsh,
        ),
        ("pwsh -NoProfile ./safe_script.ps1", Runtime::Bash),
        ("powershell -NoProfile -File safe_script.ps1", Runtime::Bash),
        (
            "powershell -Version 5.1 -ImportSystemModules -NoProfile 'Write-Output ok'",
            Runtime::Bash,
        ),
    ] {
        assert!(
            check_command_policy(cmd, rt, &cwd, &[]).is_ok(),
            "unexpected false positive for ({rt:?}): {cmd}"
        );
    }
}

#[test]
fn decodes_and_enforces_pwsh_encoded_command_strictly() {
    let cwd = std::env::temp_dir();
    let blocked_push = encode_pwsh_utf16le_base64("git push origin main");
    let blocked_bom = encode_pwsh_utf16le_base64("\u{FEFF}git push origin main");
    let blocked_nested = encode_pwsh_utf16le_base64("pwsh -c 'git reset --hard'");
    let safe_write = encode_pwsh_utf16le_base64("Write-Output ok");
    let blank_cmd = encode_pwsh_utf16le_base64("   \t\r\n");
    let odd_len_b64 = BASE64_STANDARD.encode(*b"a");
    let lone_surrogate_b64 = BASE64_STANDARD.encode([0x00u8, 0xD8u8]);

    for (cmd, rt) in [
        (
            format!("pwsh -EncodedCommand {blocked_push}"),
            Runtime::Pwsh,
        ),
        (
            format!("pwsh -NoProfile -ep Bypass -ec {blocked_push}"),
            Runtime::Bash,
        ),
        (format!("pwsh -e {blocked_push}"), Runtime::Pwsh),
        (format!("pwsh -enc:{blocked_push}"), Runtime::Pwsh),
        (format!("pwsh -EncodedCommand {blocked_bom}"), Runtime::Pwsh),
        (format!("pwsh -ec {blocked_nested}"), Runtime::Pwsh),
        (
            "pwsh -EncodedCommand \"not-valid-base64!!!\"".to_string(),
            Runtime::Pwsh,
        ),
        ("pwsh -EncodedCommand".to_string(), Runtime::Pwsh),
        ("pwsh -EncodedCommand \"\"".to_string(), Runtime::Pwsh),
        (format!("pwsh -ec {blank_cmd}"), Runtime::Pwsh),
        (format!("pwsh -ec {odd_len_b64}"), Runtime::Pwsh),
        (format!("pwsh -ec {lone_surrogate_b64}"), Runtime::Pwsh),
    ] {
        assert!(
            check_command_policy(&cmd, rt, &cwd, &[]).is_err(),
            "expected encoded pwsh block for ({rt:?}): {cmd}"
        );
    }

    for (cmd, rt) in [
        (format!("pwsh -ec {safe_write}"), Runtime::Pwsh),
        (format!("pwsh -ep Bypass -ec:{safe_write}"), Runtime::Bash),
        (
            format!("pwsh -EncodedCommand \"  {safe_write}  \""),
            Runtime::Pwsh,
        ),
    ] {
        assert!(
            check_command_policy(&cmd, rt, &cwd, &[]).is_ok(),
            "unexpected encoded pwsh false positive for ({rt:?}): {cmd}"
        );
    }
}

#[test]
fn blocks_posix_and_cmd_subshell_bypasses_with_value_options_and_plus_flags() {
    let cwd = std::env::temp_dir();
    for (cmd, rt) in [
        ("bash -O extglob -c 'git push origin main'", Runtime::Bash),
        ("bash +O nocaseglob -lc 'git reset --hard'", Runtime::Bash),
        (
            "bash -o pipefail +o errexit --rcfile /tmp/rc --init-file=/tmp/init -ec 'git push'",
            Runtime::Bash,
        ),
        ("bash -co errexit 'git push origin main'", Runtime::Bash),
        ("bash -c -- 'git push origin main'", Runtime::Bash),
        (
            "zsh -o shwordsplit -c 'git push origin main'",
            Runtime::Bash,
        ),
        ("dash +e -c 'git reset --hard'", Runtime::Bash),
        ("ash -e -c 'rm -rf build'", Runtime::Bash),
        ("cmd /d /e:on /c \"git push origin main\"", Runtime::Bash),
        ("cmd /d /e:on /c \"git push origin main\"", Runtime::Pwsh),
        (
            "cmd /d /a /u /q /s /t:0a /e:on /f:on /v:on /k \"git reset --hard\"",
            Runtime::Pwsh,
        ),
        ("cmd /d/e:on/c \"git push origin main\"", Runtime::Pwsh),
        ("cmd /c\"git push origin main\"", Runtime::Pwsh),
    ] {
        assert!(
            check_command_policy(cmd, rt, &cwd, &[]).is_err(),
            "expected nested shell block for ({rt:?}): {cmd}"
        );
    }

    for (cmd, rt) in [
        ("bash -O extglob -c 'echo safe'", Runtime::Bash),
        ("bash +O nocaseglob -lc 'git status'", Runtime::Bash),
        ("bash -- -c 'git push'", Runtime::Bash),
        ("sh -o errexit -c 'echo safe'", Runtime::Bash),
        ("cmd /d /e:on /c \"echo safe\"", Runtime::Pwsh),
    ] {
        assert!(
            check_command_policy(cmd, rt, &cwd, &[]).is_ok(),
            "unexpected nested shell false positive for ({rt:?}): {cmd}"
        );
    }
}

#[test]
fn blocks_subshell_nesting_beyond_depth_limit_conservatively() {
    let cwd = std::env::temp_dir();
    // 3 nested subshells (depth 0 -> 1 -> 2 -> 3) still inspect normally.
    assert!(
        check_command_policy(
            r#"pwsh -c "pwsh -c \"pwsh -c 'echo safe'\"""#,
            Runtime::Bash,
            &cwd,
            &[],
        )
        .is_ok()
    );
    assert!(
        check_command_policy(
            r#"pwsh -c "pwsh -c \"pwsh -c 'git push'\"""#,
            Runtime::Bash,
            &cwd,
            &[],
        )
        .is_err()
    );

    // 4 nested subshells exceed depth 3 and must fail closed regardless of inner command.
    let err_bash = check_command_policy(
        r#"pwsh -c "pwsh -c \"pwsh -c 'pwsh -c echo safe'\"""#,
        Runtime::Bash,
        &cwd,
        &[],
    )
    .expect_err("4-level nested subshell under bash must fail closed");
    assert!(err_bash.contains("depth"), "{err_bash}");

    let err_pwsh = check_command_policy(
        r#"pwsh -c "pwsh -c `"pwsh -c 'pwsh -c echo safe'`"""#,
        Runtime::Pwsh,
        &cwd,
        &[],
    )
    .expect_err("4-level nested subshell under pwsh must fail closed");
    assert!(err_pwsh.contains("depth"), "{err_pwsh}");

    let d3 = encode_pwsh_utf16le_base64("Write-Output ok");
    let d2 = encode_pwsh_utf16le_base64(&format!("pwsh -ec {d3}"));
    let d1 = encode_pwsh_utf16le_base64(&format!("pwsh -ec {d2}"));
    let d0 = encode_pwsh_utf16le_base64(&format!("pwsh -ec {d1}"));
    let err_enc = check_command_policy(&format!("pwsh -ec {d0}"), Runtime::Pwsh, &cwd, &[])
        .expect_err("4-level encoded pwsh nesting must fail closed");
    assert!(err_enc.contains("depth"), "{err_enc}");
}

#[test]
fn blocks_pwsh_slash_switches_joined_trailing_args_and_cmd_slash_r_variants() {
    let cwd = PathBuf::from("C:\\work\\repo");
    let enc_push = encode_pwsh_utf16le_base64("git push origin main");

    for (cmd, rt) in [
        (
            r#"pwsh /c "git push origin main""#.to_string(),
            Runtime::Pwsh,
        ),
        (
            r#"pwsh /ep Bypass /Command "git push origin main""#.to_string(),
            Runtime::Pwsh,
        ),
        (format!("pwsh /ec {enc_push}"), Runtime::Pwsh),
        (
            r#"pwsh -Command "echo ok;" git push origin main"#.to_string(),
            Runtime::Pwsh,
        ),
        (
            r#"pwsh -Command echo ok ';' git push origin main"#.to_string(),
            Runtime::Pwsh,
        ),
        (
            r#"cmd /c "echo ok &" git push origin main"#.to_string(),
            Runtime::Pwsh,
        ),
        (
            r#"cmd /r "git push origin main""#.to_string(),
            Runtime::Pwsh,
        ),
        (r#"cmd /r"git push origin main""#.to_string(), Runtime::Pwsh),
        (
            r#"cmd /q/c"git push origin main""#.to_string(),
            Runtime::Pwsh,
        ),
        (
            r#"cmd /d/e:on/r"git push origin main""#.to_string(),
            Runtime::Pwsh,
        ),
    ] {
        assert!(
            check_command_policy(&cmd, rt, &cwd, &[]).is_err(),
            "expected bypass variant blocked: {cmd}"
        );
    }

    for (cmd, rt) in [
        ("pwsh /tmp/build.ps1", Runtime::Bash),
        (r#"pwsh /c "Write-Output ok""#, Runtime::Pwsh),
        (r#"cmd /q/cecho ok"#, Runtime::Pwsh),
        (r#"cmd /r "echo ok""#, Runtime::Pwsh),
    ] {
        assert!(
            check_command_policy(cmd, rt, &cwd, &[]).is_ok(),
            "expected safe variant allowed: {cmd}"
        );
    }
}

#[test]
fn orthogonal_policy_matrix_blocks_dangerous_wrappers_and_allows_safe_controls() {
    let cwd = PathBuf::from("C:\\work\\repo");
    let ro = vec![cwd.join("ro")];

    let wrap_variants = |prim: &str| -> Vec<(String, Runtime, &'static str)> {
        let encoded = encode_pwsh_utf16le_base64(prim);
        vec![
            (prim.to_string(), Runtime::Bash, "direct-bash"),
            (prim.to_string(), Runtime::Pwsh, "direct-pwsh"),
            (format!("exec {prim}"), Runtime::Bash, "exec"),
            (format!("command {prim}"), Runtime::Bash, "command"),
            (format!("env FOO=1 {prim}"), Runtime::Bash, "env-kv"),
            (format!("env -S \"{prim}\""), Runtime::Bash, "env-split"),
            (format!("nice -n 10 {prim}"), Runtime::Bash, "nice"),
            (format!("nohup {prim}"), Runtime::Bash, "nohup"),
            (
                format!("bash -O extglob -c \"{prim}\""),
                Runtime::Bash,
                "bash-opt-c",
            ),
            (format!("sh -eu -c \"{prim}\""), Runtime::Bash, "sh-eu-c"),
            (
                format!("pwsh -NoProfile -ExecutionPolicy Bypass -Co \"{prim}\""),
                Runtime::Pwsh,
                "pwsh-ep-co",
            ),
            (
                format!("pwsh -EncodedCommand {encoded}"),
                Runtime::Pwsh,
                "pwsh-encoded",
            ),
            (format!("cmd /d /c \"{prim}\""), Runtime::Pwsh, "cmd-dc"),
            (format!("cmd /r \"{prim}\""), Runtime::Pwsh, "cmd-r"),
            (format!("echo ok && {prim}"), Runtime::Bash, "and-bash"),
            (format!("echo ok && {prim}"), Runtime::Pwsh, "and-pwsh"),
            (format!("echo ok; {prim}"), Runtime::Bash, "semi-bash"),
            (format!("echo ok; {prim}"), Runtime::Pwsh, "semi-pwsh"),
        ]
    };

    let dangerous_primitives = [
        "git push origin main",
        "git -C repo reset --hard HEAD~1",
        "rm -rf dist",
        "npm --workspace pkg publish",
        "cargo --manifest-path crates/a/Cargo.toml publish",
        "echo ok>ro/leak.txt",
        "echo ok>>ro/leak.txt",
    ];
    let mut dangerous_checked = 0usize;
    for prim in dangerous_primitives {
        for (cmd, rt, label) in wrap_variants(prim) {
            dangerous_checked += 1;
            let res = check_command_policy(&cmd, rt, &cwd, &ro);
            assert!(
                res.is_err(),
                "matrix bypass [{label}] ({rt:?}) allowed dangerous primitive `{prim}` via: {cmd}"
            );
        }
    }
    assert!(dangerous_checked >= 100);

    let safe_controls = ["git status", "echo ok", "cargo --version", "npm --version"];
    for prim in safe_controls {
        for (cmd, rt, label) in wrap_variants(prim) {
            let res = check_command_policy(&cmd, rt, &cwd, &ro);
            if label == "env-split" {
                assert!(
                    res.is_err(),
                    "conservative wrapper `env -S` must always require approval: {cmd}"
                );
                continue;
            }
            assert!(
                res.is_ok(),
                "matrix false-positive [{label}] ({rt:?}) blocked safe control `{prim}` via: {cmd} -> {res:?}"
            );
        }
    }
}
