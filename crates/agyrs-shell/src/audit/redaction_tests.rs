use super::*;
use proptest::prelude::*;

#[test]
fn omits_python_source_but_redacts_diagnostic_text() {
    assert_eq!(
        redact_command("print('secret')", "python"),
        "[python source omitted]"
    );
    assert_eq!(
        redact_command("print('secret')", "PYTHON"),
        "[python source omitted]"
    );
    assert_eq!(
        redact_text("Python exited with code 1 TOKEN=raw-secret"),
        "Python exited with code 1 TOKEN=[REDACTED]"
    );
}

#[test]
fn redacts_url_credentials_across_common_schemes() {
    let schemes = [
        "https://user:pass123@example.invalid/repo.git",
        "http://admin:s3cr3t@127.0.0.1:8080/api",
        "redis://default:rpass@cache.internal:6379/0",
        "rediss://default:rpass@cache.internal:6380/0",
        "mongodb://app:mpass@db.internal:27017/prod",
        "mongodb+srv://app:mpass@cluster.example.net/prod",
        "postgres://pg:pgpass@localhost:5432/app",
        "postgresql://pg:pgpass@localhost:5432/app",
        "mysql://root:mysecret@127.0.0.1:3306/db",
        "amqp://guest:guestpw@mq.internal:5672/%2f",
    ];
    for url in schemes {
        let cmd = format!("curl {url}");
        let redacted = redact_command(&cmd, "bash");
        assert!(
            redacted.contains("://[REDACTED]@"),
            "failed to mask URL: {url} -> {redacted}"
        );
        assert!(
            !redacted.contains("pass")
                && !redacted.contains("s3cr3t")
                && !redacted.contains("mysecret")
        );
    }

    // Password containing `@`
    assert_eq!(
        redact_command(
            "echo https://user:p@secret@example.invalid/repo && echo ok",
            "bash"
        ),
        "echo https://[REDACTED]@example.invalid/repo && echo ok"
    );
}

#[test]
fn redacts_bearer_basic_api_tokens_jwt_and_pem_keys() {
    let samples = [
        (
            "echo sk-proj-1234567890abcdef1234",
            "sk-proj-1234567890abcdef1234",
        ),
        (
            "echo ghp_1234567890abcdef1234567890",
            "ghp_1234567890abcdef1234567890",
        ),
        (
            "echo gho_1234567890abcdef1234567890",
            "gho_1234567890abcdef1234567890",
        ),
        (
            "echo github_pat_1234567890abcdef1234",
            "github_pat_1234567890abcdef1234",
        ),
        (
            "echo glpat-abcdefghijklmnopqrstuv",
            "glpat-abcdefghijklmnopqrstuv",
        ),
        (
            "echo xoxb-123456789012-abcdefghij",
            "xoxb-123456789012-abcdefghij",
        ),
        ("echo AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
        (
            "echo AIzaSyDaGmWKa4JsXZ-HjGw7ISLn_3namBGqeQe",
            "AIzaSyDaGmWKa4JsXZ-HjGw7ISLn_3namBGqeQe",
        ),
        (
            "echo ya29.a0AfH6SMBxYz1234567890abcdef",
            "ya29.a0AfH6SMBxYz1234567890abcdef",
        ),
        (
            "echo eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.signature12345",
            "signature12345",
        ),
        ("echo Bearer my.secret.token_val", "my.secret.token_val"),
        ("echo Basic dXNlcjpwYXNzd29yZA==", "dXNlcjpwYXNzd29yZA=="),
    ];
    for (cmd, secret) in samples {
        let out = redact_command(cmd, "bash");
        assert!(!out.contains(secret), "secret leaked in {cmd} -> {out}");
        assert!(
            out.contains("[REDACTED]"),
            "missing mask for {cmd} -> {out}"
        );
    }

    let pem =
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAsecret\n-----END RSA PRIVATE KEY-----";
    assert_eq!(redact_command(pem, "bash"), "[REDACTED]");
}

#[test]
fn redacts_assignments_options_and_ambiguous_cli_operands() {
    let marker = "fixture-secret";
    let exact_cases = [
        (
            format!("TOOL_TOKEN={marker} make test"),
            "TOOL_TOKEN=[REDACTED] make test",
            "bash",
        ),
        (
            format!("tool --client-secret {marker} build"),
            "tool --client-secret [REDACTED] build",
            "bash",
        ),
        (
            format!("mytool --pwd {marker}"),
            "mytool --pwd [REDACTED]",
            "bash",
        ),
        (
            format!("mytool --auth {marker}"),
            "mytool --auth [REDACTED]",
            "bash",
        ),
        (
            format!("curl --user reader:{marker}"),
            "curl [REDACTED]",
            "bash",
        ),
        (
            format!("curl -u reader:{marker} https://example.test"),
            "curl [REDACTED]",
            "bash",
        ),
        (
            format!("redis-cli -a {marker}"),
            "redis-cli [REDACTED]",
            "bash",
        ),
        (
            format!("echo {marker} | docker login --password-stdin"),
            "[REDACTED]",
            "bash",
        ),
        (
            format!("setx SESSION_COOKIE {marker}"),
            "setx SESSION_COOKIE [REDACTED]",
            "bash",
        ),
        (
            format!("bash -c 'curl -H \"Authorization: {marker}\"'"),
            "[REDACTED]",
            "bash",
        ),
        (
            format!("TOKEN=\"first {marker}\" echo ok"),
            "TOKEN=[REDACTED] echo ok",
            "bash",
        ),
        (
            format!("$env:API_KEY='{marker}'"),
            "$env:API_KEY=[REDACTED]",
            "pwsh",
        ),
        (
            format!("$env:API_KEY= '{marker}'"),
            "$env:API_KEY= [REDACTED]",
            "pwsh",
        ),
        (
            format!("$env:API_KEY ='{marker}'"),
            "$env:API_KEY =[REDACTED]",
            "pwsh",
        ),
        (
            format!("tool --password= {marker}"),
            "tool --password= [REDACTED]",
            "bash",
        ),
        (
            format!("cmd /c set APP_PASS= {marker} extra"),
            "cmd /c set APP_PASS= [REDACTED] [REDACTED]",
            "bash",
        ),
        (
            format!("ConvertTo-SecureString \"{marker}\" -AsPlainText"),
            "[REDACTED]",
            "pwsh",
        ),
        (
            format!(
                "\"C:\\Program Files\\node.exe\" worker.cjs \"first\nlast\" --password {marker}"
            ),
            "\"C:\\Program Files\\node.exe\" worker.cjs \"first\nlast\" --password [REDACTED]",
            "bash",
        ),
    ];
    for (cmd, expected, shell) in exact_cases {
        let actual = redact_command(&cmd, shell);
        assert_eq!(actual, expected, "for command: {cmd}");
        assert!(!actual.contains(marker));
    }

    let ambiguous = [
        (
            "bash",
            format!("echo {marker} | gh auth login --with-token"),
        ),
        ("bash", format!("az keyvault secret set --value={marker}")),
        (
            "bash",
            format!("curl -H \"Authorization: Bearer {marker}\" https://example.test"),
        ),
        ("pwsh", format!("$env:SESSION_COOKIE = \"{marker}\"")),
        ("bash", format!("cmd /c set APP_PASS=first {marker}")),
    ];
    for (shell, cmd) in ambiguous {
        let out = redact_command(&cmd, shell);
        assert!(!out.contains(marker), "leaked marker in {cmd} -> {out}");
        assert!(out.contains("[REDACTED]"));
    }
}

#[test]
fn preserves_ordinary_commands_paths_sql_and_public_config_values() {
    let safe_cases = [
        ("git status --short", "bash"),
        ("curl -X POST https://api.example.test/v1/items", "bash"),
        (
            "curl -sSX DELETE https://api.example.test/v1/items/1",
            "bash",
        ),
        (
            "curl -X PUT -H 'Content-Type: application/json' https://api.example.test",
            "bash",
        ),
        ("docker ps -a", "bash"),
        ("curl https://example.test/status", "bash"),
        (
            "curl -H \"Accept: application/json\" https://example.com",
            "bash",
        ),
        ("curl --user-agent ua https://example.com", "bash"),
        ("npm config get cache", "bash"),
        ("aws s3 ls", "bash"),
        ("cat src/login.ts", "bash"),
        ("git log --grep=login", "bash"),
        ("git commit -m \"fix login bug\"", "bash"),
        ("git grep API_KEY", "bash"),
        ("cat docs/password-policy.md", "bash"),
        ("node -e \"console.log({ token: 1 })\"", "bash"),
        ("git commit -m \"token: fix\"", "bash"),
        ("git config set user.name alice", "bash"),
        ("reg add HKCU\\X /v Start /d auto", "bash"),
        ("net user bob", "bash"),
        ("mytool --password-prompt", "bash"),
        ("docker run -p 8080:80 mydocker login", "bash"),
        ("Get-Item Env:PATH", "pwsh"),
        (
            "TOKEN_EXPIRES_IN=3600 TOKEN_TYPE=Bearer AWS_DEFAULT_OUTPUT=json COOKIE_DOMAIN=example.com npm test",
            "bash",
        ),
        (
            "sqlite3 app.db \"SELECT id, name FROM users WHERE active = 1\"",
            "bash",
        ),
        (r"dir C:\Users\demo\Documents\project", "bash"),
    ];
    for (cmd, shell) in safe_cases {
        assert_eq!(
            redact_command(cmd, shell),
            cmd,
            "should not alter safe command"
        );
    }

    // Mixed public and secret values on the same line: public survives, secret is masked.
    assert_eq!(
        redact_text(
            "TOKEN_EXPIRES_IN=3600 TOKEN_TYPE=Bearer AWS_DEFAULT_OUTPUT=json TOKEN=secret-val"
        ),
        "TOKEN_EXPIRES_IN=3600 TOKEN_TYPE=Bearer AWS_DEFAULT_OUTPUT=json TOKEN=[REDACTED]"
    );
}

#[test]
fn redacts_escaped_quotes_outer_quoted_assignments_and_unspaced_separators() {
    let secret = "hunter2";
    let cases = [
        // Escaped quotes inside double quotes, PowerShell backtick, ANSI-C $'...', POSIX '...' and outside quotes.
        (
            "bash",
            r#"rg "\"TODO" src && MY_SECRET=hunter2 mycli --token custom_tok_123"#,
            r#"rg "\"TODO" src && MY_SECRET=[REDACTED] mycli --token [REDACTED]"#,
        ),
        (
            "pwsh",
            r#"Write-Host "a`"b"; $env:MY_SECRET='hunter2'"#,
            r#"Write-Host "a`"b"; $env:MY_SECRET=[REDACTED]"#,
        ),
        (
            "pwsh",
            r#"Write-Host "a``"; $env:MY_SECRET='hunter2'"#,
            r#"Write-Host "a``"; $env:MY_SECRET=[REDACTED]"#,
        ),
        (
            "bash",
            r#"printf $'don\'t\n' && MY_SECRET=hunter2"#,
            r#"printf $'don\'t\n' && MY_SECRET=[REDACTED]"#,
        ),
        (
            "bash",
            r#"printf $'trail\\' && MY_SECRET=hunter2"#,
            r#"printf $'trail\\' && MY_SECRET=[REDACTED]"#,
        ),
        (
            "bash",
            r#"echo "trail\\" && MY_SECRET=hunter2"#,
            r#"echo "trail\\" && MY_SECRET=[REDACTED]"#,
        ),
        (
            "bash",
            r#"echo 'C:\dir\' && MY_SECRET=hunter2"#,
            r#"echo 'C:\dir\' && MY_SECRET=[REDACTED]"#,
        ),
        (
            "bash",
            r#"echo \"hello && MY_SECRET=hunter2"#,
            r#"echo \"hello && MY_SECRET=[REDACTED]"#,
        ),
        (
            "bash",
            r#"echo \'hello && MY_SECRET=hunter2"#,
            r#"echo \'hello && MY_SECRET=[REDACTED]"#,
        ),
        // Reverse guard: escaped quote inside assignment value must not swallow the trailing command.
        (
            "bash",
            r#"API_KEY="abc\"hunter2" && cargo test --release"#,
            r#"API_KEY=[REDACTED] && cargo test --release"#,
        ),
        // Outer-quoted assignments preserve outer quote delimiters and respect public allowlist.
        (
            "bash",
            r#"cmd /c set "API_KEY=hunter2""#,
            r#"cmd /c set "API_KEY=[REDACTED]""#,
        ),
        (
            "bash",
            r#"set "API_KEY=hunter2 extra" && echo ok"#,
            r#"set "API_KEY=[REDACTED]" && echo ok"#,
        ),
        (
            "bash",
            r#"docker run -e "MY_SECRET=hunter2" alpine"#,
            r#"docker run -e "MY_SECRET=[REDACTED]" alpine"#,
        ),
        (
            "bash",
            r#"env "DB_PASSWORD=hunter2" ./app"#,
            r#"env "DB_PASSWORD=[REDACTED]" ./app"#,
        ),
        (
            "bash",
            r#"env 'DB_PASSWORD=hunter2' ./app"#,
            r#"env 'DB_PASSWORD=[REDACTED]' ./app"#,
        ),
        ("bash", "'API_KEY=hunter2'", "'API_KEY=[REDACTED]'"),
        (
            "bash",
            r#"docker run -e "TOKEN_TYPE=Bearer" -e "TOKEN_EXPIRES_IN=3600" -e "MY_SECRET=hunter2""#,
            r#"docker run -e "TOKEN_TYPE=Bearer" -e "TOKEN_EXPIRES_IN=3600" -e "MY_SECRET=[REDACTED]""#,
        ),
        // Unspaced shell separators split cleanly and reset cmd `set` state.
        (
            "bash",
            "cd app;MY_SECRET=hunter2 ./run",
            "cd app;MY_SECRET=[REDACTED] ./run",
        ),
        (
            "bash",
            "echo ok&&API_KEY=hunter2",
            "echo ok&&API_KEY=[REDACTED]",
        ),
        (
            "bash",
            "echo ok||API_KEY=hunter2",
            "echo ok||API_KEY=[REDACTED]",
        ),
        (
            "bash",
            "echo ok|API_KEY=hunter2 ./run",
            "echo ok|API_KEY=[REDACTED] ./run",
        ),
        (
            "bash",
            "cmd /c set APP_PASS=hunter2&echo done",
            "cmd /c set APP_PASS=[REDACTED]&echo done",
        ),
        (
            "bash",
            "cmd /c set APP_PASS=hunter2;MY_TOKEN=hunter2",
            "cmd /c set APP_PASS=[REDACTED];MY_TOKEN=[REDACTED]",
        ),
        (
            "bash",
            r#"cd app;"MY_SECRET=hunter2";echo ok"#,
            r#"cd app;"MY_SECRET=[REDACTED]";echo ok"#,
        ),
    ];

    for (shell, cmd, expected) in cases {
        let actual = redact_command(cmd, shell);
        assert_eq!(actual, expected, "for command: {cmd}");
        assert!(
            !actual.contains(secret),
            "secret leaked in {cmd} -> {actual}"
        );
    }

    // Reverse guard check on exact prompt example and empty assignment before separator.
    assert_eq!(
        redact_command(r#"API_KEY="abc\"def" && cargo test --release"#, "bash"),
        "API_KEY=[REDACTED] && cargo test --release"
    );
    assert_eq!(
        redact_command("API_KEY=;echo ok", "bash"),
        "API_KEY=;echo ok"
    );

    // Backticks inside double quotes are NOT escape characters in bash or generic text
    // (only in PowerShell): command substitution and SQL backticks must not swallow trailing secrets.
    let bash_backtick = format!("echo \"`hostname`\" && API_KEY={secret}");
    assert_eq!(
        redact_command(&bash_backtick, "bash"),
        "echo \"`hostname`\" && API_KEY=[REDACTED]"
    );
    let sql_backtick = format!("mysql -e \"SELECT `col`\" && MY_SECRET={secret}");
    assert_eq!(
        redact_command(&sql_backtick, "bash"),
        "mysql -e \"SELECT `col`\" && MY_SECRET=[REDACTED]"
    );
    assert_eq!(
        redact_text(&sql_backtick),
        "mysql -e \"SELECT `col`\" && MY_SECRET=[REDACTED]"
    );
}

#[test]
fn redacts_mixed_case_powershell_env_assignments() {
    let cases = [
        "$Env:API_KEY='my-secret-key'",
        "$eNv:DB_PASSWORD=\"hunter2-pass\"",
        "$ENV:CUSTOM_TOKEN=abc123token",
        "$env:AUTH_SECRET = 'xyz-secret'",
        "Write-Output ok; $Env:GITHUB_TOKEN='ghp_secretvalue'",
    ];
    for cmd in cases {
        let out = redact_command(cmd, "pwsh");
        assert!(
            out.contains("[REDACTED]"),
            "expected [REDACTED] for pwsh assignment: {cmd} -> {out}"
        );
        for leaked in [
            "my-secret-key",
            "hunter2-pass",
            "abc123token",
            "xyz-secret",
            "ghp_secretvalue",
        ] {
            assert!(
                !out.contains(leaked),
                "secret {leaked} leaked in redacted output: {cmd} -> {out}"
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn redacts_high_entropy_secrets_while_preserving_allowlist_params_across_quotes(
        secret_body in "[A-Za-z0-9]{20,30}",
        secret_prefix in prop::sample::select(&["sk-proj-", "ghp_", "glpat-", "npm_"][..]),
        quote_mode in 0u8..4u8,
        shell in prop::sample::select(&["bash", "pwsh"][..]),
        note_text in "[a-z0-9 ]{0,12}",
    ) {
        let secret = format!("{secret_prefix}{secret_body}");
        let allowlist = "TOKEN_EXPIRES_IN=3600 TOKEN_TYPE=Bearer AWS_DEFAULT_OUTPUT=json";
        let cmd = match quote_mode {
            0 => format!("{allowlist} API_KEY={secret} echo \"{note_text}\""),
            1 => format!("echo '\"escaped\" {note_text}'; {allowlist} --api-key '{secret}'"),
            2 => format!("echo 'C:\\dir\\' && {allowlist} MY_TOKEN=\"{secret}\""),
            _ => format!("{allowlist} echo \"{secret}\" && echo '{note_text}'"),
        };

        let out = redact_command(&cmd, shell);
        prop_assert!(
            !out.contains(&secret),
            "secret {} leaked in shell={} cmd={:?} -> {:?}",
            secret,
            shell,
            cmd,
            out
        );
        prop_assert!(
            out.contains("[REDACTED]"),
            "missing [REDACTED] marker for shell={} cmd={:?} -> {:?}",
            shell,
            cmd,
            out
        );
        for allowed in [
            "TOKEN_EXPIRES_IN=3600",
            "TOKEN_TYPE=Bearer",
            "AWS_DEFAULT_OUTPUT=json",
        ] {
            prop_assert!(
                out.contains(allowed),
                "allowlist param {} stripped in shell={} cmd={:?} -> {:?}",
                allowed,
                shell,
                cmd,
                out
            );
        }
    }
}

proptest! {
    #[test]
    fn output_redaction_consumes_full_overlapping_runtime_values(
        stem in "[a-z]{8,26}",
        suffix in "[0-9]{2,8}",
        reverse in any::<bool>(),
    ) {
        let longer = format!("{stem}_{suffix}");
        let mut values = vec![stem.clone(), longer.clone()];
        if reverse {
            values.reverse();
        }
        let raw = format!("before [{longer}] [{stem}] [{longer}] after");
        let masked = super::redact_output_text(&raw, &values);
        prop_assert_eq!(masked, "before [[REDACTED]] [[REDACTED]] [[REDACTED]] after");
    }
}

#[test]
fn redact_output_text_masks_tokens_urls_env_assigns_and_extra_secrets_longest_first() {
    let extra = vec![
        "short7".to_string(),
        "supersecret".to_string(),
        "supersecret_extended".to_string(),
    ];
    let raw = concat!(
        "It's fine: prefix supersecret_extended and supersecret and short7\n",
        "ghp_1234567890abcdef1234567890\n",
        "gho_1234567890abcdef1234567890\n",
        "github_pat_1234567890abcdef1234\n",
        "sk-ant-1234567890abcdef1234\n",
        "AIzaSyDemoKeyValue123456789012345\n",
        "AKIAIOSFODNN7EXAMPLE\n",
        "Authorization: Bearer my.jwt.token_value\n",
        "Authorization: Basic dXNlcjpwYXNz\n",
        "https://alice:hunter2@git.example.com/org/repo\n",
        "SECRET_KEY=top_secret_val\n",
        "PWD=/d/agyrs AWS_REGION=us-east-1 TOKEN_TYPE=Bearer\n",
    );
    let out = super::redact_output_text(raw, &extra);
    assert!(out.contains("prefix [REDACTED] and [REDACTED] and short7"));
    assert!(!out.contains("supersecret"));
    assert!(!out.contains("_extended"));
    assert!(!out.contains("ghp_1234567890abcdef1234567890"));
    assert!(!out.contains("gho_1234567890abcdef1234567890"));
    assert!(!out.contains("github_pat_1234567890abcdef1234"));
    assert!(!out.contains("sk-ant-1234567890abcdef1234"));
    assert!(!out.contains("AIzaSyDemoKeyValue123456789012345"));
    assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"));
    assert!(!out.contains("my.jwt.token_value"));
    assert!(!out.contains("dXNlcjpwYXNz"));
    assert!(!out.contains("alice:hunter2"));
    assert!(!out.contains("top_secret_val"));
    assert!(out.contains("SECRET_KEY=[REDACTED]"));
    assert!(out.contains("PWD=/d/agyrs AWS_REGION=us-east-1 TOKEN_TYPE=Bearer"));
    assert!(out.contains("It's fine:"));
}
