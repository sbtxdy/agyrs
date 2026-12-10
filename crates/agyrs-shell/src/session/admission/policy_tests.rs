use super::*;
use uuid::Uuid;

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
