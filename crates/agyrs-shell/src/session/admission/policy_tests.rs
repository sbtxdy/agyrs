use super::*;
use crate::exec::encode_pwsh_utf16le_base64;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use uuid::Uuid;

#[test]
fn interactive_stdin_rejects_command_consumers_but_allows_data_readers() {
    for (command, runtime) in [
        ("bash -s", Runtime::Bash),
        ("echo ready && exec env A=B sh", Runtime::Bash),
        ("cat | cmd.exe /q", Runtime::Bash),
        ("read op; \"$op\"", Runtime::Bash),
        ("source /dev/stdin", Runtime::Bash),
        ("pwsh -NoProfile -", Runtime::Pwsh),
        ("& 'C:\\Path With Spaces\\python.exe' -", Runtime::Pwsh),
        ("python -ui -c 'print(1)'", Runtime::Bash),
        ("python -X dev", Runtime::Bash),
        ("python -X utf8 -i -c 'print(1)'", Runtime::Bash),
        ("python -W ignore -uic 'print(1)'", Runtime::Bash),
        (
            "py -3.11 --check-hash-based-pycs default -i tool.py",
            Runtime::Pwsh,
        ),
        (
            "$command = [Console]::ReadLine(); & $command",
            Runtime::Pwsh,
        ),
        ("& \"${command}\"", Runtime::Pwsh),
        ("& ([Console]::ReadLine())", Runtime::Pwsh),
        ("node --interactive", Runtime::Bash),
        ("node -r util -i -e 'console.log(1)'", Runtime::Bash),
        (
            "node --title demo --eval 'console.log(1)' --interactive",
            Runtime::Pwsh,
        ),
        ("node -e 'eval(payload)'", Runtime::Bash),
        ("node -ie 'console.log(1)'", Runtime::Bash),
        ("node -ei '//.js'", Runtime::Bash),
        ("node -e \"require('repl').start()\"", Runtime::Bash),
        (
            "node -e \"new Function(require('fs').readFileSync(0,'utf8'))()\"",
            Runtime::Bash,
        ),
        (
            "node -e \"require('vm').runInThisContext('1+1')\"",
            Runtime::Bash,
        ),
        ("if false; then :; elif bash -s; then :; fi", Runtime::Bash),
        ("until bash -s; do :; done", Runtime::Bash),
        ("coproc bash -s", Runtime::Bash),
        ("x=sh; ba$x -s", Runtime::Bash),
        ("x=bash; /usr/bin/$x -s", Runtime::Bash),
        (
            "$ExecutionContext.InvokeCommand.InvokeScript([Console]::In.ReadToEnd())",
            Runtime::Pwsh,
        ),
        (
            "([scriptblock]::Create([Console]::In.ReadToEnd())).Invoke()",
            Runtime::Pwsh,
        ),
        ("perl -ne 'eval'", Runtime::Bash),
        ("perl -e 'eval <>'", Runtime::Bash),
        ("ruby -e 'eval gets'", Runtime::Bash),
        ("php -a dummy.php", Runtime::Bash),
        ("print(eval(input()))", Runtime::Python),
        ("exec(input())", Runtime::Python),
        ("compile(sys.stdin.read(), 'text', 'exec')", Runtime::Python),
        ("code.interact()", Runtime::Python),
    ] {
        assert!(
            check_interactive_input(command, runtime).is_err(),
            "{command}"
        );
    }
    for (command, runtime) in [
        ("read -r answer; printf '%s' \"$answer\"", Runtime::Bash),
        ("exec cat", Runtime::Bash),
        ("[Console]::ReadLine()", Runtime::Pwsh),
        ("print(input(), flush=True)", Runtime::Python),
        ("python -u -c 'print(input())'", Runtime::Bash),
        (
            "python -X utf8 -W ignore -c 'print(input())' -i",
            Runtime::Bash,
        ),
        ("python -Wignore -Xu foo.py -i", Runtime::Bash),
        (
            "$answer = [Console]::ReadLine(); Write-Output $answer",
            Runtime::Pwsh,
        ),
        ("& 'cat.exe' $file", Runtime::Pwsh),
        ("Write-Output 'literal & $value'", Runtime::Pwsh),
        ("node ./tool.js", Runtime::Bash),
        ("node -r util ./tool.js -i", Runtime::Bash),
        ("node --title demo -e 'console.log(1)'", Runtime::Pwsh),
        ("perl -ne 'print'", Runtime::Bash),
        ("ruby -e 'puts gets'", Runtime::Bash),
        ("php ./tool.php", Runtime::Bash),
    ] {
        assert!(
            check_interactive_input(command, runtime).is_ok(),
            "{command}"
        );
    }
}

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
fn classifies_git_switches_and_shell_escapes() {
    let cwd = Path::new(r"C:\work\repo");
    for (command, runtime) in [
        ("git restore -s HEAD .", Runtime::Bash),
        ("git restore -sSomeBranch .", Runtime::Bash),
        ("git restore -SW .", Runtime::Pwsh),
        ("git branch -Df feature", Runtime::Bash),
        (r"git restore -- .\", Runtime::Pwsh),
        (r"git checkout .\", Runtime::Pwsh),
        ("git push --progress", Runtime::Bash),
        ("git push --dry-run --progress --no-dry-run", Runtime::Bash),
        ("git push -- -n", Runtime::Bash),
        ("git push --push-option --dry-run origin", Runtime::Bash),
        ("git push -n --no-dry-run", Runtime::Bash),
        (r"g\it pu\sh", Runtime::Bash),
        (r"git reset --ha\rd", Runtime::Bash),
        (r"echo x > .g\it/config", Runtime::Bash),
        (r"cmd /c g^it pu^sh", Runtime::Pwsh),
        (r#"cmd /d/c"git pu^sh""#, Runtime::Bash),
        (r#"cmd /c "git re^set --hard""#, Runtime::Pwsh),
        ("Remove-Item -r -fo dist", Runtime::Pwsh),
        ("ri -r -f dist", Runtime::Pwsh),
        ("Remove-Item -Re:$true -Fo:$true dist", Runtime::Pwsh),
        ("rm -Rf dist", Runtime::Bash),
    ] {
        assert!(
            check_command_policy(command, runtime, cwd, &[]).is_err(),
            "{command}"
        );
    }
    for command in [
        "git restore -S .",
        "git branch -d feature",
        "git restore --source=HEAD -S .",
        "git -C repo push --dry-run origin main",
        "git push -n",
        "git push --verbose --dry-run --tags",
        "git push --dry-run --progress",
        "git push --progress -n",
        r"cmd /c git sta^tus",
        r#"echo "g\it pu\sh""#,
    ] {
        assert!(
            check_command_policy(command, Runtime::Bash, cwd, &[]).is_ok(),
            "{command}"
        );
    }
}

#[test]
fn classifies_writers_by_target_and_set_content_by_path_binding() {
    let cwd = Path::new(r"C:\work\repo");
    let protected = [cwd.join("ro")];
    for (command, runtime) in [
        ("echo test | tee -a ok.txt ro/result", Runtime::Bash),
        ("tee ~/.config/gh/hosts.yml", Runtime::Bash),
        ("sc ~/.kube/config content", Runtime::Pwsh),
        ("ac -Path:~/.docker/config.json x", Runtime::Pwsh),
        ("clc -LiteralPath ~/.pypirc", Runtime::Pwsh),
        ("ni -ItemType File -Path ~/.netrc", Runtime::Pwsh),
        (
            r"Set-Content -Encoding utf8 .\ro\file.txt value",
            Runtime::Pwsh,
        ),
        ("Set-Content -Val text ro/out", Runtime::Pwsh),
        ("Set-Content safe, ro/out text", Runtime::Pwsh),
        ("Set-Content -Value text -Path ro/out", Runtime::Pwsh),
        ("Tee-Object -FilePath ro/out", Runtime::Pwsh),
        ("dd if=input of=ro/out", Runtime::Bash),
        ("sed -i 's/a/b/' ro/file", Runtime::Bash),
        ("sed -Ei.bak 's/a/b/' .git/config", Runtime::Bash),
        ("sed --in-place=.bak 's/a/b/' ~/.netrc", Runtime::Bash),
        ("sed --in 's/a/b/' ro/file", Runtime::Bash),
        ("sed --in=.bak 's/a/b/' .git/config", Runtime::Pwsh),
        ("sed --in-pl 's/a/b/' ~/.netrc", Runtime::Bash),
        ("Start-Process git -ArgumentList push", Runtime::Pwsh),
    ] {
        assert!(
            check_command_policy(command, runtime, cwd, &protected).is_err(),
            "{command}"
        );
    }
    for (command, runtime) in [
        ("Set-Content out.txt 'ro/value'", Runtime::Pwsh),
        ("Set-Content -Path safe.txt '~/.ssh/id_rsa'", Runtime::Pwsh),
        ("sc -LiteralPath:out.txt '~/.kube/config'", Runtime::Pwsh),
        ("tee -a writable/log", Runtime::Bash),
        ("dd if=ro/file of=writable/copy", Runtime::Bash),
        ("sed -n '1p' ro/file", Runtime::Bash),
        ("sed -i 's/a/b/' writable/file", Runtime::Bash),
        ("sed --in 's/a/b/' writable/file", Runtime::Bash),
        ("sed -n '1p' -- --in ro/file", Runtime::Bash),
        ("sed -e 's/--in/x/' ro/file", Runtime::Bash),
    ] {
        assert!(
            check_command_policy(command, runtime, cwd, &protected).is_ok(),
            "{command}"
        );
    }
}

#[test]
fn sed_in_place_checks_input_files_and_preserves_read_only_scripts() {
    let cwd = Path::new(r"C:\work\repo");
    let protected = [cwd.join("ro")];
    for command in [
        "sed --in -f ro/rules.sed writable/file",
        "sed --in-place=.bak --file 'ro/my rules.sed' -- writable/file",
        "sed -Ei.bak --file=ro/rules.sed --expression 's/.git/config/' writable/file",
        "sed -i -nfro/rules.sed -e 's/.git/config/' writable/file",
        "sed -i -f ro/one.sed -f ro/two.sed --expression=p writable/file",
        "sed --in -- 's/.git/config/' writable/file",
        "sed -i --line-length 80 's/.git/config/' writable/file",
        "sed -f --in ro/input",
        "sed --file -i ro/input",
        "sed -n -e 'p' -- --in ro/input",
    ] {
        let result = check_command_policy(command, Runtime::Bash, cwd, &protected);
        assert!(result.is_ok(), "{command} -> {result:?}");
    }
    for command in [
        "sed --in -f ro/rules.sed ro/out",
        "sed --in --file=ro/rules.sed writable/file ro/out",
        "sed --in-pl --fi ro/rules.sed -- ro/out",
        "sed -i -nfro/rules.sed ro/out",
        "sed -i -nep ro/out",
        "sed --in -e 's/.git/config/' -- ro/out",
        "sed --in --expression=p ro/out",
        "sed -i --expr 'p' ro/out",
        "sed -i -- 's/a/b/' ro/out",
        "sed -i -e p -- -f ro/out",
        "sed -f -- -i ro/out",
        "sed -i ro/out -f ro/rules.sed",
        "sed -i -l 80 -e p ro/out",
    ] {
        assert_eq!(
            check_command_policy(command, Runtime::Bash, cwd, &protected),
            Err("sed targeting protected path 'ro/out'".to_owned()),
            "{command}"
        );
    }
}

#[test]
fn recognizes_start_process_aliases_only_in_powershell_command_position() {
    let cwd = Path::new(r"C:\work\repo");
    for (command, runtime) in [
        ("saps git -ArgumentList push", Runtime::Pwsh),
        ("start git -ArgumentList push", Runtime::Pwsh),
        ("& 'SaPs' -FilePath git", Runtime::Pwsh),
        (
            "pwsh -Command 'START git -ArgumentList push'",
            Runtime::Bash,
        ),
    ] {
        assert_eq!(
            check_command_policy(command, runtime, cwd, &[]),
            Err("PowerShell Start-Process".to_owned()),
            "{command}"
        );
    }
    for (command, runtime) in [
        ("Write-Output 'start git'", Runtime::Pwsh),
        ("npm start", Runtime::Pwsh),
        ("start.exe help", Runtime::Pwsh),
        ("start report.txt", Runtime::Bash),
        ("saps --help", Runtime::Bash),
    ] {
        assert!(
            check_command_policy(command, runtime, cwd, &[]).is_ok(),
            "{command}"
        );
    }
    assert!(check_native_policy("start.exe", &["help".into()], cwd, &[]).is_ok());
}

#[test]
fn binds_powershell_path_parameters_and_checks_every_target_element() {
    let cwd = Path::new(r"C:\work\repo");
    let protected = [cwd.join("ro")];
    for command in [
        "Set-Content -Pat:ro/secret.txt 'x'",
        "Set-Content -Path:a.txt,ro/out 'hi'",
        "Set-Content -Pat:a.txt, ro/out 'hi'",
        "Remove-Item -Lit:.git/config",
        "Copy-Item -Dest ro/out safe.txt",
        "Set-Content safe.txt,ro/out val",
        "Set-Content ~/.netrc, safe.txt val",
        "Set-Content -Value a, b ro/out",
        "Set-Content -Va:'a,b', 'c' ro/out",
        "Set-Content -Pat: 'ok', 'ro/a,b' -Value 'text'",
        r#"Set-Content -LiT:"safe,one","ro/a b" 'x'"#,
        "Set-Content -Val @('a', 'b') ro/out",
        "Set-Content -Path @('safe,one', 'ro/two') 'x'",
        "Set-Content 'one' , 'two',\n'ro/three' 'text'",
        "Set-Content -Val:'' -Fo ro/out",
        "Set-Content -Inc a, b -Enc utf8 ro/out 'x'",
        "Add-Content -PaTh safe.txt,ro/out -Val a,b",
        "Clear-Content -LP:safe.txt,~/.netrc",
        "Remove-Item -f ro/out",
        "Remove-Item -PSPath 'ok','ro/out'",
        "Tee-Object -File:ro/out",
        "Out-File -FiLeP 'ro/file name'",
        "Rename-Item safe -NewN:ro/out",
        "Move-Item -Des:'ro/out' safe.txt",
        "Copy-Item -Lit:safe.txt ro/out",
        "Copy-Item -Path a, b -Dest:'ro/out'",
    ] {
        let result = check_command_policy(command, Runtime::Pwsh, cwd, &protected);
        assert!(
            matches!(&result, Err(reason) if reason.contains("targeting protected path")),
            "{command} -> {result:?}"
        );
    }
}

#[test]
fn preserves_powershell_literal_commas_content_arrays_and_copy_sources() {
    let cwd = Path::new(r"C:\work\repo");
    let protected = [cwd.join("ro")];
    for command in [
        "Set-Content 'safe,ro/out' 'ro/value'",
        "Set-Content safe`,ro/out text",
        "Set-Content 'safe,' ro/value",
        "Set-Content 'a','b' 'ro/value', '~/.netrc'",
        r#"Set-Content -Pat:"a,ro/name",'b' -Val:ro/one, "ro/two""#,
        "Set-Content -Value 'ro/one', 'ro/two' safe.txt",
        "Set-Content -Val:'ro/value', a -Lit:ok",
        "Set-Content ok '-Pat:ro/out'",
        "Set-Content -Force:$true -Passthru -Enc utf8 ok 'ro/value'",
        "Set-Content -Fil 'ro/filter' ok 'ro/value'",
        "Set-Content -Path @('one', 'two') -Value @('ro/one', 'ro/two')",
        "Add-Content ok 'ro/value'",
        "Out-File -File:ok -InputO 'ro/input'",
        "Copy-Item -Dest ok ro/source",
        "Copy-Item -Pat:ro/a, ro/b ok",
        "Copy-Item 'ro/a','ro/b' -Dest:ok",
        "Copy-Item -Lit:ro/src ok",
        "tee.exe safe,ro/file",
    ] {
        let result = check_command_policy(command, Runtime::Pwsh, cwd, &protected);
        assert!(result.is_ok(), "{command} -> {result:?}");
    }
    assert!(check_command_policy("tee safe,ro/file", Runtime::Bash, cwd, &protected).is_ok());
    assert!(check_native_policy("tee.exe", &["safe,ro/file".into()], cwd, &protected).is_ok());
}

#[test]
fn classifies_package_and_image_publish_commands() {
    let cwd = Path::new(r"C:\work\repo");
    for command in [
        "pnpm publish",
        "pnpm -w publish",
        "pnpm --filter package publish",
        "pnpm --store-dir ... publish",
        "pnpm --store-dir=cache --filter pkg publish",
        "yarn publish",
        "yarn workspace package npm publish",
        "yarn workspaces foreach npm publish",
        "yarn workspaces foreach -A --include pkg -j 2 npm publish",
        "uv --project pkg publish",
        "uv --python 3.12 publish",
        "uv -p 3.12 --project pkg publish",
        "poetry publish --build",
        "uv publish",
        "yarn npm publish",
        "dotnet nuget push pkg.nupkg",
        "docker push example",
        "docker -l debug push",
        "docker compose -f compose.yml push",
        "docker --context local compose --file=one.yml -f two.yml -p demo push",
        "docker compose --profile local build --push .",
        "docker --context local image push example",
        "docker buildx build --push .",
    ] {
        assert!(
            check_command_policy(command, Runtime::Bash, cwd, &[]).is_err(),
            "{command}"
        );
    }
    for command in [
        "pnpm run publish",
        "pnpm --store-dir publish run test",
        "pnpm --store-dir cache run publish",
        "yarn test publish",
        "yarn workspace publish test",
        "yarn workspaces foreach -A run publish",
        "yarn workspaces foreach --include publish npm info pkg",
        "uv run publish",
        "uv --python 3.12 run publish",
        "poetry run publish",
        "dotnet publish",
        "dotnet nuget list source",
        "docker image ls",
        "docker -l debug run push",
        "docker compose -f push config",
        "docker compose -f compose.yml run push",
        "docker buildx build --push=false .",
    ] {
        assert!(
            check_command_policy(command, Runtime::Bash, cwd, &[]).is_ok(),
            "{command}"
        );
    }
    let args = ["compose", "-f", "compose.yml", "push"].map(String::from);
    assert!(check_native_policy("docker.exe", &args, cwd, &[]).is_err());
}

#[test]
fn allows_inspection_while_preserving_execution_and_host_environment_checks() {
    let cwd = Path::new(r"C:\work\repo");
    for command in [
        "wsl --list",
        "wsl --status",
        "WSL.exe --version",
        "rg ANTIGRAVITY_TOKEN src",
        "git grep 'ANTIGRAVITY_SESSION'",
        "echo ANTIGRAVITY_TOKEN",
    ] {
        assert!(
            check_command_policy(command, Runtime::Bash, cwd, &[]).is_ok(),
            "{command}"
        );
    }
    for tool in ["wc", "stat", "file", "head", "tail"] {
        let command = format!(r"find . -exec {tool} {{}} \;");
        assert!(
            check_command_policy(&command, Runtime::Bash, cwd, &[]).is_ok(),
            "{command}"
        );
    }
    for command in [
        "wsl --status git push",
        "wsl --version --exec git status",
        "find . -exec wc {} + -exec rm {} +",
        "rg $ANTIGRAVITY_TOKEN src",
        "git grep ${ANTIGRAVITY_SESSION}",
        "printenv 'ANTIGRAVITY_TOKEN'",
        "cmd /c echo %ANTIGRAVITY_SESSION%",
        "echo $env:ANTIGRAVITY_TOKEN",
        r#"node -e "console.log(process.env['ANTIGRAVITY_TOKEN'])""#,
    ] {
        assert!(
            check_command_policy(command, Runtime::Bash, cwd, &[]).is_err(),
            "{command}"
        );
    }
    assert!(check_native_policy("wsl.exe", &["--status".into()], cwd, &[]).is_ok());
    assert!(check_native_policy("printenv.exe", &["ANTIGRAVITY_TOKEN".into()], cwd, &[]).is_err());
}

#[test]
fn limits_inline_exceptions_to_literal_prints_and_one_local_python_remove() {
    let cwd = Path::new(r"C:\work\repo");
    let protected = [cwd.join("ro")];
    for script in [
        "print('git push')",
        r#"print("os.remove('ro/file')")"#,
        "print('import subprocess')",
        "import os; os.remove('file.txt')",
        "import os\nos.remove('tmp/file.txt')",
        r"os.remove(r'tmp\file.txt')",
    ] {
        assert!(
            check_command_policy(script, Runtime::Python, cwd, &protected).is_ok(),
            "{script}"
        );
    }
    for script in [
        "print('ok'); os.remove('ro/file')",
        "print(os.system('git push'))",
        "print(os.getenv('ANTIGRAVITY_TOKEN'))",
        "print(os.environ.get('ANTIGRAVITY_TOKEN'))",
        "os.remove(name)",
        "os.remove('one'); os.remove('two')",
        "os.remove('../other/file')",
        "os.remove('C:/other/file')",
        "os.remove('.git/config')",
        "os.remove('ro/file')",
        "os.remove('file', dir_fd=other)",
        r"os.remove('ro\\file')",
        r"os.remove('file\x2etxt')",
        "os.unlink('file')",
        "shutil.rmtree('tmp')",
    ] {
        assert!(
            check_command_policy(script, Runtime::Python, cwd, &protected).is_err(),
            "{script}"
        );
    }
    for command in [
        r#"python -c "print('git push')""#,
        r#"node -e "console.log('git push')""#,
    ] {
        assert!(
            check_command_policy(command, Runtime::Bash, cwd, &protected).is_ok(),
            "{command}"
        );
    }
}

#[test]
fn allows_static_python_subprocess_calls_and_rechecks_each_argv() {
    let cwd = Path::new(r"C:\work\repo");
    for command in [
        r#"python -c "import subprocess; r = subprocess.run(['python', 'app.py', '--help'], capture_output=True, text=True); print(r.stdout)""#,
        r#"python -c "import sys, subprocess; out = subprocess.check_output([sys.executable, 'test.py', '-k', 'smoke']); print(out)""#,
        r#"python -c "import subprocess; subprocess.run(('pytest', '-q'), shell=False); subprocess.run(['python', r'tests\smoke.py'])""#,
    ] {
        for runtime in [Runtime::Bash, Runtime::Pwsh] {
            check_command_policy(command, runtime, cwd, &[]).unwrap();
        }
    }
    for script in [
        "import subprocess; subprocess.run(['python', 'a.py'])",
        "import subprocess; subprocess.call(('pytest',))",
        "import subprocess\nsubprocess.check_call(\n args=['pytest', '-q',], cwd='tests', shell=False,\n)",
        r#"import subprocess; subprocess.Popen(args=["python", "a\\b.py", "a,);'[]", 'it\'s ok'])"#,
        r#"import subprocess; subprocess.run(["git", "st\x61tus"], cwd=r"tests\unit", timeout=3)"#,
        "import subprocess; subprocess.run(['python', '-c', 'print(42)'])",
        r#"import subprocess; subprocess.run(['python', '-cimport subprocess; subprocess.run(["echo"])'])"#,
    ] {
        check_command_policy(script, Runtime::Python, cwd, &[]).unwrap();
        check_native_policy("python", &["-c".into(), script.into()], cwd, &[]).unwrap();
    }
}

#[test]
fn accepts_literal_cli_input_and_prints_multiple_results() {
    let cwd = Path::new(r"C:\work\repo");
    for script in [
        r"import subprocess; r = subprocess.run(['python', 'app.py'], input='hello\n', capture_output=True, text=True); print(r.returncode, r.stdout, r.stderr)",
        r"import subprocess; r = subprocess.run(['python', 'app.py'], input='1\n2\n', text=True); print('rc=', r.returncode, sep='', end='\n')",
        r"import sys, subprocess; r = subprocess.run(input=r'a,b', args=[sys.executable, 'app.py'], text=True); print('a,b', r, r.stdout, end='', sep='|',)",
        r"import subprocess; r = subprocess.run(['python', 'app.py']); print(r, 'hello',)",
    ] {
        check_command_policy(script, Runtime::Python, cwd, &[]).unwrap();
        for runtime in [Runtime::Bash, Runtime::Pwsh] {
            check_command_policy(&format!(r#"python -c "{script}""#), runtime, cwd, &[]).unwrap();
        }
    }
}

#[test]
fn rejects_dynamic_input_and_print_side_effects() {
    let cwd = Path::new(r"C:\work\repo");
    for call in [
        "run(['python', 'app.py'], input=user_var)",
        "run(['python', 'app.py'], env={'PATH': '/tmp'})",
        "run(['python', 'app.py'], input=f'{x}')",
        "run(['python', 'app.py'], input=b'hello')",
        "run(['python', 'app.py'], input='a' + 'b')",
        "run(['python', 'app.py'], input='a', input='b')",
        r"run(['python', 'app.py'], input='\0')",
        "run(['python', '-'], input='print(1)', text=True)",
        "run(['bash'], input='echo hello', text=True)",
        "run(['python', 'app.py']); print(r.stdout, file=open('~/.gemini/config/pwn', 'w'))",
        "run(['python', 'app.py']); print(eval('1'))",
        "run(['python', 'app.py']); print(r.stdout, file=stream)",
        "run(['python', 'app.py']); print(r.stdout.strip())",
        "run(['python', 'app.py']); print(r.stdout[0])",
        "run(['python', 'app.py']); print(r.stdout + 'x')",
        "run(['python', 'app.py']); print(r, True)",
        "run(['python', 'app.py']); print(r, None)",
        "run(['python', 'app.py']); print(r, sep=x)",
        "run(['python', 'app.py']); print(r, end='', end='')",
        "run(['python', 'app.py']); print(r, sep='', sep='')",
        "run(['python', 'app.py']); print(sep='', r)",
        "run(['python', 'app.py']); print(r,,)",
        r"run(['python', 'app.py']); print('a\x00b')",
        r"run(['python', 'app.py']); print(r, end='\0')",
    ] {
        let script = format!("import subprocess; r = subprocess.{call}");
        let err = check_command_policy(&script, Runtime::Python, cwd, &[]).expect_err(call);
        assert_eq!(err, SUBPROCESS_DENIED, "{call}");
    }
    let script = r#"import subprocess; subprocess.run(['python', 'app.py'], input="os.getenv('ANTIGRAVITY_FOO')")"#;
    let err = check_command_policy(script, Runtime::Python, cwd, &[]).unwrap_err();
    assert!(err.contains("ANTIGRAVITY_"), "{err}");
}

#[test]
fn rejects_unverified_python_subprocess_syntax() {
    let cwd = Path::new(r"C:\work\repo");
    for call in [
        "run()",
        "run([])",
        "run(())",
        "run(('git'))",
        "run([''])",
        "run(['echo', 'hi')",
        "run(['echo', 'hi])",
        "run(['echo']",
        "run(['echo']))",
        "run('echo ok', shell=True)",
        "run(['echo'], shell=True)",
        "run(['echo', 'ok'], shell=flag)",
        "run(['echo'], shell=0)",
        "run(['echo'], shell=False, shell=True)",
        "run(['echo', 'ok'], executable='/bin/sh')",
        "Popen(['echo'], -1, 'sh')",
        "run(['git', cmd])",
        "run([f'g{x}', 'push'])",
        "run([b'git', 'push'])",
        "run(['git', 'pu' + 'sh'])",
        "run(['git', 'pu' 'sh'])",
        "run(['git', '%s' % cmd])",
        "run(['git', '{}'.format(cmd)])",
        "run(['git', str(cmd)])",
        "run(['echo', sys.executable])",
        "run(cmd)",
        "run(args=cmd)",
        "run(*a)",
        "run([*a])",
        "run(['echo', 'hi'], **kw)",
        "run(['echo'], cwd=path)",
        "run(['echo'], cwd='a' + 'b')",
        "run(['echo'], args=['echo'])",
        "run(['echo'], env=env)",
        "getoutput('echo ok')",
        "run(['echo']); f = subprocess.run",
        "run(['echo']); print(subprocess)",
        "run(['echo']); # subprocess.run(['echo'])",
        "run(['echo', 'subprocess.run([])'])",
        r#"run(['python', '-c', 'import subprocess; subprocess.run(["echo"])', 'import subprocess; subprocess.run(["echo"])'])"#,
    ] {
        let script = format!("import sys, subprocess; subprocess.{call}");
        let err = check_command_policy(&script, Runtime::Python, cwd, &[]).expect_err(call);
        assert_eq!(err, "inline script subprocess execution", "{call}");
    }
    for script in [
        "subprocess.run(['echo'])",
        "import subprocess; print('module present')",
        "from subprocess import run; run(['echo', 'hi'])",
        "import subprocess as sp; sp.run(['echo', 'hi'])",
        "import subprocess; getattr(subprocess, 'run')(['echo', 'hi'])",
        "__import__('subprocess').run(['echo', 'hi'])",
        "import subprocess; f = subprocess.run; f(['echo', 'hi'])",
        "import subprocess; subprocess.run = f; subprocess.run(['echo'])",
        "import sys, subprocess; sys.executable = 'git'; subprocess.run([sys.executable, 'push'])",
        "import subprocess; subprocess.run([sys.executable, 'push'])",
        "# import subprocess\nsubprocess.run(['echo'])",
        "s = 'import subprocess'; subprocess.run(['echo'])",
    ] {
        assert!(
            check_command_policy(script, Runtime::Python, cwd, &[]).is_err(),
            "{script}"
        );
    }
    for interpreter in ["node -e", "ruby -e", "perl -e", "php -r"] {
        let command = format!(r#"{interpreter} "import subprocess; subprocess.run(['echo'])""#);
        assert!(
            check_command_policy(&command, Runtime::Bash, cwd, &[]).is_err(),
            "{command}"
        );
    }
}

#[test]
fn enforces_child_policy_and_protected_cwd_for_python_subprocess() {
    let cwd = Path::new(r"C:\work\repo");
    let protected = [cwd.join("tests").join("ro")];
    for args in [
        "['git', 'push', 'origin', 'main']",
        "['rm', '-rf', 'foo']",
        "['git', 'reset', '--hard']",
        r"['g\x69t', 'pu\u0073h']",
        r"['g\151t', '\U00000070ush']",
        "['bash', '-c', 'git push']",
        "['pwsh', '-Command', 'Remove-Item -Recurse -Force foo']",
        r#"['python', '-c', 'import os; os.system("whoami")']"#,
        "['cmd', '/c', 'del /f /q a']",
        "['echo'], cwd='~/.gemini/config'",
        "['echo'], cwd='tests/ro'",
        "['touch', 'ro/file'], cwd='tests'",
        r#"['python', '-c', 'import subprocess; subprocess.run(["git", "push"])']"#,
    ] {
        let script = format!("import subprocess; subprocess.run({args})");
        assert!(
            check_command_policy(&script, Runtime::Python, cwd, &protected).is_err(),
            "{args}"
        );
    }
    for tail in [
        "subprocess.run(['git', 'push'])",
        "open('~/.gemini/config/x', 'w').write('x')",
        "shutil.rmtree('x')",
        "print(os.environ['ANTIGRAVITY_FOO'])",
        "os.system('echo')",
        "os.popen('echo')",
        "os.execv('a', ['a'])",
        "os.spawnl(1, 'a')",
        "pty.spawn('echo')",
        "asyncio.create_subprocess_exec('echo')",
        "import importlib",
        "getattr(x, 'run')",
        "eval('1')",
        "exec('pass')",
        "compile('pass', 'x', 'exec')",
    ] {
        let script = format!("import subprocess; subprocess.run(['python', '--version']); {tail}");
        assert!(
            check_command_policy(&script, Runtime::Python, cwd, &protected).is_err(),
            "{tail}"
        );
    }
}

#[test]
fn python_subprocess_shares_shell_recursion_budget() {
    let cwd = Path::new(r"C:\work\repo");
    let wrap =
        |script: &str| format!("import subprocess; subprocess.run(['python', '-c', {script:?}])");
    let mut script = "print(1)".to_owned();
    for _ in 0..MAX_RECURSION_DEPTH {
        script = wrap(&script);
        check_command_policy(&script, Runtime::Python, cwd, &[]).unwrap();
    }
    let err = check_command_policy(&wrap(&script), Runtime::Python, cwd, &[]).unwrap_err();
    assert!(err.contains("depth"), "{err}");
    let nested = wrap("import subprocess; subprocess.run(['git', 'push'])");
    assert_eq!(
        check_command_policy(&nested, Runtime::Python, cwd, &[]).unwrap_err(),
        "git push"
    );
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
fn codex_checkout_is_writable_only_within_its_own_tree() {
    let codex = agyrs_core::paths::get_home_dir().unwrap().join(".codex");
    let id = Uuid::new_v4().to_string();
    let repo = codex.join("worktrees").join(&id).join("repo");
    let cwd = repo.join("src");
    for (command, runtime) in [
        ("printf ok > out.txt", Runtime::Bash),
        ("rm ../out.txt", Runtime::Bash),
        (r"Set-Content .\out.txt ok", Runtime::Pwsh),
        ("Set-Content out.txt cd", Runtime::Pwsh),
        ("import os; os.remove('out.txt')", Runtime::Python),
    ] {
        let result = check_command_policy(command, runtime, &cwd, &[]);
        assert!(result.is_ok(), "{command}: {result:?}");
    }
    let absolute = format!("echo ok > '{}/out.txt'", repo.display());
    assert!(check_command_policy(&absolute, Runtime::Pwsh, &cwd, &[]).is_ok());
    assert!(check_command_policy(&absolute, Runtime::Pwsh, &codex, &[]).is_err());
    for alias in ["~", "$HOME", "$env:USERPROFILE", "%USERPROFILE%"] {
        let expanded = format!("Set-Content {alias}/.CoDeX/WORKTREES/{id}/repo/out.txt ok");
        let result = check_command_policy(&expanded, Runtime::Pwsh, &cwd, &[]);
        assert!(result.is_ok(), "{expanded}: {result:?}");
        assert!(check_command_policy(&expanded, Runtime::Pwsh, &codex, &[]).is_err());
    }
    for command in [
        "rm ..",
        "rm ../../other/src/foo",
        "rm ../../../other/repo/src/foo",
        "echo bad > ../../../../config.toml",
        "echo bad > ~/.codex/auth.json",
        "echo bad > ../.GIT/config",
        "cd ../../../.. && echo bad > config.toml",
        "env -C ../../../.. rm config.toml",
        "echo bad > $path",
        "rm -rf output",
    ] {
        let result = check_command_policy(command, Runtime::Bash, &cwd, &[]);
        assert!(result.is_err(), "{command}");
    }
    for protected in [codex, repo, cwd.join("out.txt")] {
        assert!(check_command_policy("rm out.txt", Runtime::Bash, &cwd, &[protected]).is_err());
    }
}

#[test]
fn node_stdio_is_not_a_file_write_and_does_not_hide_other_operations() {
    let cwd = Path::new(r"C:\work\readonly");
    let check = |script: &str| {
        let args = ["-e".to_owned(), script.to_owned()];
        check_native_policy("node.exe", &args, cwd, &[cwd.to_owned()])
    };
    for script in [
        "process.stdout.write('x'.repeat(9000))",
        "process . stderr . write ('warning')",
        "process.stdout.write('out'); process.stderr.write('err')",
        "const n = 1\nprocess.stdout.write('x'.repeat(n))",
        "function f() { return process.stdout.write('ok') }",
        "process.stdout.write(String(process.stderr.write('ok')))",
    ] {
        let result = check(script);
        assert!(result.is_ok(), "{script}: {result:?}");
    }
    for script in [
        "log.write('out')",
        "another_process.stdout.write('out')",
        "$process.stdout.write('out')",
        "obj.process.stdout.write('out')",
        "obj. process.stdout.write('out')",
        "process.stdout.write('x'); log.write('out')",
        "process.stdout.write(require('fs').writeFileSync('out', 'x'))",
        "require('fs').writeFileSync('out', 'x'); process.stdout.write('ok')",
        "process.stderr.write('x'); require('fs').unlinkSync('out')",
        "process.stdout.write(process.env.ANTIGRAVITY_TOKEN)",
    ] {
        assert!(check(script).is_err(), "{script}");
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
