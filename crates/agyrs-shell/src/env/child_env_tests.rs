use super::*;
use std::path::PathBuf;

fn pair(k: &str, v: &str) -> (String, String) {
    (k.to_string(), v.to_string())
}

#[test]
fn enforces_non_interactive_overrides_defaults_and_omissions() {
    let host = vec![
        pair("EDITOR", "vim"),
        pair("git_terminal_prompt", "1"),
        pair("GIT_PAGER", "less"),
        pair("FORCE_COLOR", "3"),
        pair("CLICOLOR_FORCE", "1"),
        pair("AGYRS_SHELL_COMMAND_SCRIPT", "secret-internal"),
        pair("AGYRS_SHELL_COMMAND_SOURCE", "secret-source"),
        pair("AGYRS_SHELL_COMPACT_DEFAULT", "1"),
        pair("AGYRS_SHELL_REDACT_OUTPUT", "1"),
        pair("AGYRS_SHELL_BASH", r"C:\Git\usr\bin\bash.exe"),
        pair("SystemRoot", r"C:\Windows"),
    ];
    let built = build_child_env_from(&host, None, None, false);

    // Forced overrides win regardless of host casing
    assert_eq!(built.get("EDITOR"), Some("true"));
    assert_eq!(built.get("VISUAL"), Some("true"));
    assert_eq!(built.get("GIT_EDITOR"), Some("true"));
    assert_eq!(built.get("GIT_SEQUENCE_EDITOR"), Some("true"));
    assert_eq!(built.get("GIT_ASKPASS"), Some(""));
    assert_eq!(built.get("SSH_ASKPASS"), Some(""));
    assert_eq!(built.get("GIT_TERMINAL_PROMPT"), Some("0"));
    assert_eq!(built.get("GCM_INTERACTIVE"), Some("never"));

    // Host value preserved when set; defaults added when absent
    assert_eq!(built.get("GIT_PAGER"), Some("less"));
    assert_eq!(built.get("PAGER"), Some("cat"));
    assert_eq!(built.get("NO_COLOR"), Some("1"));
    assert_eq!(built.get("PYTHONUTF8"), Some("1"));
    assert_eq!(built.get("PYTHONIOENCODING"), Some("utf-8"));
    assert_eq!(built.get("PYTHONUNBUFFERED"), Some("1"));
    assert_eq!(built.get("POWERSHELL_UPDATECHECK"), Some("Off"));
    assert_eq!(built.get("MSYS2_PATH_TYPE"), Some("inherit"));
    assert_eq!(built.get("NO_UPDATE_NOTIFIER"), Some("1"));

    // Default UTF-8 locale injected when LANG/LC_ALL are unset; other vars remain omitted
    assert_eq!(built.get("LANG"), Some("C.UTF-8"));
    assert_eq!(built.get("TERM"), None);
    assert_eq!(built.get("CI"), None);
    assert_eq!(built.get("npm_config_yes"), None);
    assert_eq!(built.get("npm_config_fund"), None);

    // Stripped internal & forced-color variables; AGYRS_SHELL_BASH retained
    assert_eq!(built.get("FORCE_COLOR"), None);
    assert_eq!(built.get("CLICOLOR_FORCE"), None);
    assert_eq!(built.get("AGYRS_SHELL_COMMAND_SCRIPT"), None);
    assert_eq!(built.get("AGYRS_SHELL_COMMAND_SOURCE"), None);
    assert_eq!(built.get("AGYRS_SHELL_COMPACT_DEFAULT"), None);
    assert_eq!(built.get("AGYRS_SHELL_REDACT_OUTPUT"), None);
    assert_eq!(
        built.get("AGYRS_SHELL_BASH"),
        Some(r"C:\Git\usr\bin\bash.exe")
    );

    // Windows defaults filled
    assert_eq!(built.get("PATHEXT"), Some(DEFAULT_PATHEXT));
    assert_eq!(built.get("COMSPEC"), Some(r"C:\Windows\System32\cmd.exe"));

    // Path conversion off by default
    assert!(!built.path_conversion);
    assert_eq!(built.get("MSYS_NO_PATHCONV"), Some("1"));

    // Explicit host PYTHONIOENCODING is preserved
    let host_py_enc = vec![pair("PYTHONIOENCODING", "gb18030")];
    let kept_py_enc = build_child_env_from(&host_py_enc, None, None, false);
    assert_eq!(kept_py_enc.get("PYTHONIOENCODING"), Some("gb18030"));
}

#[test]
fn telemetry_and_pip_defaults_respect_host_values_but_gcm_stays_non_interactive() {
    let defaults = [
        "POWERSHELL_TELEMETRY_OPTOUT",
        "DOTNET_CLI_TELEMETRY_OPTOUT",
        "PIP_DISABLE_PIP_VERSION_CHECK",
    ];
    let mut host = vec![pair("gcm_interactive", "always")];
    for key in defaults {
        host.push(pair(&key.to_ascii_lowercase(), "0"));
    }
    for for_bash in [false, true] {
        let built = build_child_env_from(&[], None, None, for_bash);
        let overridden = build_child_env_from(&host, None, None, for_bash);
        for key in defaults {
            assert_eq!(built.get(key), Some("1"), "{key}");
            assert_eq!(overridden.get(key), Some("0"), "{key}");
            assert!(overridden.vars.iter().any(|(name, _)| name == key));
        }
        assert_eq!(built.get("GCM_INTERACTIVE"), Some("never"));
        assert_eq!(overridden.get("GCM_INTERACTIVE"), Some("never"));
    }
}

#[test]
fn host_only_variables_are_not_inherited_even_when_preserved() {
    for scrub in ["0", "1"] {
        let built = build_child_env_from(
            &[
                pair("AGYRS_SHELL_SCRUB_ENV", scrub),
                pair("AGYRS_SHELL_PRESERVE_ENV", "ANTIGRAVITY_TEST"),
                pair("Antigravity_Test", "host-only"),
                pair("PROJECT_ANTIGRAVITY_TEST", "project"),
            ],
            None,
            None,
            false,
        );
        assert_eq!(built.get("ANTIGRAVITY_TEST"), None);
        assert_eq!(built.scrubbed_credentials.is_empty(), scrub == "0");
        assert_eq!(built.get("PROJECT_ANTIGRAVITY_TEST"), Some("project"));
    }
}

#[test]
fn scrubs_credentials_only_when_enabled_and_honors_preserve_and_public_names() {
    let host = vec![
        pair("AGYRS_SHELL_SCRUB_ENV", "1"),
        pair("AGYRS_SHELL_PRESERVE_ENV", "keep_token, My_Custom_Key"),
        pair("OPENAI_API_KEY", "sk-secret"),
        pair("MY-API-KEY", "hyphen-secret"),
        pair("SESSION_COOKIE", "cookie-secret"),
        pair("KEEP_TOKEN", "kept-val"),
        pair("my_custom_key", "kept-case-insensitive"),
        pair("TOKEN_EXPIRES_IN", "3600"),
        pair("TOKEN_TYPE", "Bearer"),
        pair("AWS_DEFAULT_OUTPUT", "json"),
        pair("AWS_REGION", "us-east-1"),
        pair("COOKIE_DOMAIN", "example.com"),
    ];
    let built = build_child_env_from(&host, None, None, false);

    assert_eq!(built.get("OPENAI_API_KEY"), None);
    assert_eq!(built.get("MY-API-KEY"), None);
    assert_eq!(built.get("SESSION_COOKIE"), None);
    assert!(
        built
            .scrubbed_credentials
            .iter()
            .any(|n| n == "OPENAI_API_KEY")
    );
    assert!(built.scrubbed_credentials.iter().any(|n| n == "MY-API-KEY"));
    assert!(
        built
            .scrubbed_credentials
            .iter()
            .any(|n| n == "SESSION_COOKIE")
    );

    // Preserved and public config names survive
    assert_eq!(built.get("KEEP_TOKEN"), Some("kept-val"));
    assert_eq!(built.get("my_custom_key"), Some("kept-case-insensitive"));
    assert_eq!(built.get("TOKEN_EXPIRES_IN"), Some("3600"));
    assert_eq!(built.get("TOKEN_TYPE"), Some("Bearer"));
    assert_eq!(built.get("AWS_DEFAULT_OUTPUT"), Some("json"));
    assert_eq!(built.get("AWS_REGION"), Some("us-east-1"));
    assert_eq!(built.get("COOKIE_DOMAIN"), Some("example.com"));

    // Without AGYRS_SHELL_SCRUB_ENV, credentials are inherited
    let host_unscrubbed = vec![pair("OPENAI_API_KEY", "sk-secret")];
    let inherited = build_child_env_from(&host_unscrubbed, None, None, false);
    assert_eq!(inherited.get("OPENAI_API_KEY"), Some("sk-secret"));
    assert!(inherited.scrubbed_credentials.is_empty());
}

#[test]
fn child_scrubbing_keeps_public_settings_and_counts_distinct_filtered_names() {
    let public = [
        ("SSH_AUTH_SOCK", "agent.sock"),
        ("HF_HOME", "cache"),
        ("HF_ENDPOINT", "https://mirror.invalid"),
        ("AWS_REGION", "us-east-1"),
        ("AWS_PROFILE", "dev"),
        ("AWS_RETRY_MODE", "standard"),
        ("AZURE_SUBSCRIPTION_ID", "subscription"),
        ("AZURE_TENANT_ID", "tenant"),
        ("OPENAI_ORG_ID", "org"),
        ("next_public_maps_api_key", "public"),
        ("database_url", "postgres://localhost:5432/app"),
        ("REDIS_URL", "redis://[::1]:6379/0"),
        ("HTTPS_PROXY", "http://proxy.invalid:8080"),
    ];
    let mut host = vec![
        pair("AGYRS_SHELL_SCRUB_ENV", "1"),
        pair("AGYRS_SHELL_PRESERVE_ENV", " keep_token "),
        pair("KEEP_TOKEN", "preserved"),
        pair("AWS_ACCESS_KEY_ID", "synthetic"),
        pair("aws_access_key_id", "duplicate"),
        pair("AZURE_STORAGE_CONNECTION_STRING", "synthetic"),
        pair("NEXT_PUBLIC_URL", "https://sample@service.invalid"),
        pair("HTTP_PROXY", "sample@proxy.invalid:8080"),
    ];
    host.extend(public.map(|(key, value)| pair(key, value)));
    let built = build_child_env_from(&host, None, None, false);
    for (key, value) in public {
        assert_eq!(built.get(key), Some(value), "{key}");
    }
    assert_eq!(built.get("KEEP_TOKEN"), Some("preserved"));
    let filtered = [
        "AWS_ACCESS_KEY_ID",
        "AZURE_STORAGE_CONNECTION_STRING",
        "NEXT_PUBLIC_URL",
        "HTTP_PROXY",
    ];
    assert_eq!(built.scrubbed_credentials, filtered);
    for name in filtered {
        assert_eq!(built.get(name), None, "{name}");
    }
}

#[test]
fn path_merge_only_rebuilds_inherited_entries() {
    let host = [
        pair("AGYRS_SHELL_SCRUB_ENV", "1"),
        pair("Path", "https://sample@service.invalid/bin"),
        pair("PATH", r"C:\Tools"),
    ];
    let built = build_child_env_from(&host, None, None, false);
    assert_eq!(built.get("PATH"), Some(r"C:\Tools"));
    assert_eq!(built.scrubbed_credentials, ["Path"]);
}

#[test]
fn scrubs_url_credential_values_and_dev_tokens_without_touching_safe_names() {
    let host = vec![
        pair("AGYRS_SHELL_SCRUB_ENV", "1"),
        pair("AGYRS_SHELL_PRESERVE_ENV", "KEPT_PROXY"),
        pair("HTTP_PROXY", "http://alice:s3cr3t@proxy.corp:8080"),
        pair("HTTPS_PROXY", "http://proxy.corp:8080"),
        pair("KEPT_PROXY", "http://bob:pw@proxy.corp:8080"),
        pair("CUSTOM_DSN", "postgres://admin:pw@db.internal:5432/app"),
        pair("GITHUB_PAT", "ghp_secret"),
        pair("NPM_CONFIG__AUTH", "base64-auth"),
        pair("DB_PWD", "db-secret"),
        pair("GIT_AUTHOR_NAME", "Alice"),
        pair("NODE_PATH", r"C:\node_modules"),
        pair("PWD", r"D:\repo"),
    ];
    let built = build_child_env_from(&host, None, None, false);

    assert_eq!(built.get("HTTP_PROXY"), None);
    assert_eq!(built.get("CUSTOM_DSN"), None);
    assert_eq!(built.get("GITHUB_PAT"), None);
    assert_eq!(built.get("NPM_CONFIG__AUTH"), None);
    assert_eq!(built.get("DB_PWD"), None);
    for key in [
        "HTTP_PROXY",
        "CUSTOM_DSN",
        "GITHUB_PAT",
        "NPM_CONFIG__AUTH",
        "DB_PWD",
    ] {
        assert!(
            built.scrubbed_credentials.iter().any(|n| n == key),
            "expected {key} in scrubbed_credentials: {:?}",
            built.scrubbed_credentials
        );
    }

    assert_eq!(built.get("HTTPS_PROXY"), Some("http://proxy.corp:8080"));
    assert_eq!(
        built.get("KEPT_PROXY"),
        Some("http://bob:pw@proxy.corp:8080")
    );
    assert_eq!(built.get("GIT_AUTHOR_NAME"), Some("Alice"));
    assert_eq!(built.get("NODE_PATH"), Some(r"C:\node_modules"));
    assert_eq!(built.get("PWD"), Some(r"D:\repo"));
}

#[test]
fn inserts_companion_dirs_before_system32_and_demotes_windowsapps_behind_real_python() {
    let det = BashDetection {
        path: PathBuf::from(r"C:\Git\usr\bin\bash.exe"),
        companion_dirs: vec![
            PathBuf::from(r"C:\Git\usr\bin"),
            PathBuf::from(r"C:\Git\ucrt64\bin"),
        ],
        candidates: Vec::new(),
        incomplete: false,
        source: Some("AGYRS_SHELL_BASH env".to_string()),
        git_path: None,
        is_git_install: true,
        env_value: None,
        env_valid: true,
        env_directory: false,
    };
    let host = vec![
        pair("SystemRoot", r"C:\Windows"),
        pair(
            "Path",
            r#"C:\UserTools;"C:\Users\u\AppData\Local\Microsoft\WindowsApps";C:\Windows\System32;C:\Python312"#,
        ),
    ];
    let built = build_child_env_from(&host, Some(&det), Some(Path::new(r"C:\Python312")), true);
    let parts: Vec<&str> = built.get("PATH").unwrap().split(';').collect();
    assert_eq!(
        parts,
        [
            r"C:\UserTools",
            r"C:\Git\usr\bin",
            r"C:\Git\ucrt64\bin",
            r"C:\Windows\System32",
            r"C:\Python312",
            r#""C:\Users\u\AppData\Local\Microsoft\WindowsApps""#,
        ]
    );
    assert_eq!(built.get("MSYSTEM"), Some("UCRT64"));

    // Keeping WindowsApps order when opted in
    let mut host_keep = host;
    host_keep.push(pair("AGYRS_SHELL_KEEP_WINDOWSAPPS_ORDER", "true"));
    let kept = build_child_env_from(
        &host_keep,
        Some(&det),
        Some(Path::new(r"C:\Python312")),
        true,
    );
    let kept_parts: Vec<&str> = kept.get("PATH").unwrap().split(';').collect();
    let apps_pos = kept_parts
        .iter()
        .position(|d| is_windowsapps_dir(Path::new(d)))
        .unwrap();
    let py_pos = kept_parts
        .iter()
        .position(|d| *d == r"C:\Python312")
        .unwrap();
    assert!(apps_pos < py_pos);
}

#[test]
fn appends_companion_dirs_when_system32_absent_and_toggles_pathconv() {
    let det = BashDetection {
        path: PathBuf::from(r"C:\msys64\usr\bin\bash.exe"),
        companion_dirs: vec![PathBuf::from(r"C:\msys64\usr\bin")],
        candidates: Vec::new(),
        incomplete: false,
        source: None,
        git_path: None,
        is_git_install: false,
        env_value: None,
        env_valid: false,
        env_directory: false,
    };
    let host = vec![
        pair("PATH", r"C:\CustomBin"),
        pair("AGYRS_SHELL_PATHCONV", "true"),
        pair("msys_no_pathconv", "1"),
    ];
    let built = build_child_env_from(&host, Some(&det), None, true);
    assert!(built.path_conversion);
    assert_eq!(built.get("MSYS_NO_PATHCONV"), None);
    assert_eq!(built.get("PATH"), Some(r"C:\CustomBin;C:\msys64\usr\bin"));
}

#[test]
fn injects_utf8_home_for_non_ascii_userprofile_without_overwriting_explicit_home() {
    let non_ascii = r"C:\Users\测试用户";
    let host = vec![pair("USERPROFILE", non_ascii)];
    let built = build_child_env_from(&host, None, None, true);
    assert_eq!(built.get("HOME"), Some(non_ascii));

    let host_explicit = vec![
        pair("USERPROFILE", non_ascii),
        pair("HOME", r"D:\custom-home"),
    ];
    let kept = build_child_env_from(&host_explicit, None, None, true);
    assert_eq!(kept.get("HOME"), Some(r"D:\custom-home"));
}

#[test]
fn derives_msystem_from_primary_companion_subsystem_when_shim_dir_coexists() {
    let det_ucrt = BashDetection {
        path: PathBuf::from(r"C:\Git\usr\bin\bash.exe"),
        companion_dirs: vec![
            PathBuf::from(r"C:\Git\usr\bin"),
            PathBuf::from(r"C:\Git\ucrt64\bin"),
            PathBuf::from(r"C:\Git\mingw64\bin"),
        ],
        candidates: Vec::new(),
        incomplete: false,
        source: Some("AGYRS_SHELL_BASH env".to_string()),
        git_path: None,
        is_git_install: true,
        env_value: None,
        env_valid: true,
        env_directory: false,
    };
    let host = vec![
        pair("SystemRoot", r"C:\Windows"),
        pair("PATH", r"C:\Windows\System32"),
    ];
    let built = build_child_env_from(&host, Some(&det_ucrt), None, true);
    assert_eq!(built.get("MSYSTEM"), Some("UCRT64"));
    let parts: Vec<&str> = built.get("PATH").unwrap().split(';').collect();
    assert_eq!(
        parts,
        [
            r"C:\Git\usr\bin",
            r"C:\Git\ucrt64\bin",
            r"C:\Git\mingw64\bin",
            r"C:\Windows\System32",
        ]
    );

    let mut host_explicit = host;
    host_explicit.push(pair("MSYSTEM", "CLANG64"));
    let preserved = build_child_env_from(&host_explicit, Some(&det_ucrt), None, true);
    assert_eq!(preserved.get("MSYSTEM"), Some("CLANG64"));
}

#[test]
fn injects_utf8_lang_only_when_lang_and_lc_all_are_unset_or_empty() {
    let default_built = build_child_env_from(&[], None, None, true);
    assert_eq!(default_built.get("LANG"), Some("C.UTF-8"));

    let with_lang = build_child_env_from(&[pair("LANG", "en_US.UTF-8")], None, None, true);
    assert_eq!(with_lang.get("LANG"), Some("en_US.UTF-8"));

    let with_lower_lang = build_child_env_from(&[pair("lang", "zh_CN.UTF-8")], None, None, true);
    assert_eq!(with_lower_lang.get("LANG"), Some("zh_CN.UTF-8"));

    let with_lc_all = build_child_env_from(&[pair("LC_ALL", "C")], None, None, true);
    assert_eq!(with_lc_all.get("LANG"), None);
    assert_eq!(with_lc_all.get("LC_ALL"), Some("C"));

    let with_lower_lc_all =
        build_child_env_from(&[pair("lc_all", "en_US.UTF-8")], None, None, true);
    assert_eq!(with_lower_lc_all.get("LANG"), None);
    assert_eq!(with_lower_lc_all.get("LC_ALL"), Some("en_US.UTF-8"));

    let with_empty_lang = build_child_env_from(&[pair("LANG", "")], None, None, true);
    assert_eq!(with_empty_lang.get("LANG"), Some("C.UTF-8"));

    let with_both_empty =
        build_child_env_from(&[pair("LANG", ""), pair("LC_ALL", "")], None, None, true);
    assert_eq!(with_both_empty.get("LANG"), Some("C.UTF-8"));

    let with_empty_lang_and_lc_all =
        build_child_env_from(&[pair("LANG", ""), pair("LC_ALL", "C")], None, None, true);
    assert_eq!(with_empty_lang_and_lc_all.get("LANG"), Some(""));
    assert_eq!(with_empty_lang_and_lc_all.get("LC_ALL"), Some("C"));
}

#[test]
fn merges_trailing_path_entries_without_reordering_host_path() {
    let host = vec![
        pair("Path", r"C:\First;C:\Windows\System32"),
        pair(
            "PATH",
            r"c:\windows\system32\;C:\Program Files\LLVM\bin;C:\Users\dev\.cargo\bin",
        ),
    ];
    let built = build_child_env_from(&host, None, None, false);
    let parts: Vec<&str> = built.get("PATH").unwrap().split(';').collect();
    assert_eq!(
        parts,
        [
            r"C:\First",
            r"C:\Windows\System32",
            r"C:\Program Files\LLVM\bin",
            r"C:\Users\dev\.cargo\bin",
        ]
    );
}

fn assert_exact_var(vars: &[(String, String)], key: &str, value: &str) {
    let matches: Vec<(&str, &str)> = vars
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        matches,
        vec![(key, value)],
        "expected exact uppercase key {key}"
    );
}

#[test]
fn canonicalizes_case_sensitive_posix_keys_in_raw_vars() {
    let host = vec![
        pair("lang", "zh_CN.UTF-8"),
        pair("lc_all", "en_US.UTF-8"),
        pair("ci", "false"),
        pair("no_color", "0"),
        pair("path", r"C:\Tools"),
        pair("home", r"C:\Users\dev"),
        pair("msystem", "CLANG64"),
    ];
    let built = build_child_env_from(&host, None, None, true);

    assert_exact_var(&built.vars, "LANG", "zh_CN.UTF-8");
    assert_exact_var(&built.vars, "LC_ALL", "en_US.UTF-8");
    assert_exact_var(&built.vars, "CI", "false");
    assert_exact_var(&built.vars, "NO_COLOR", "0");
    assert_exact_var(&built.vars, "PATH", r"C:\Tools");
    assert_exact_var(&built.vars, "HOME", r"C:\Users\dev");
    assert_exact_var(&built.vars, "MSYSTEM", "CLANG64");

    // Blank/whitespace locale values trigger LANG=C.UTF-8 with exact uppercase keys.
    let blank_locale =
        build_child_env_from(&[pair("Lang", "   "), pair("Lc_All", "")], None, None, true);
    assert_exact_var(&blank_locale.vars, "LANG", "C.UTF-8");
    assert_exact_var(&blank_locale.vars, "LC_ALL", "");

    // Single mixed-case LC_ALL keeps LANG unset while canonicalizing LC_ALL.
    let only_lc_all = build_child_env_from(&[pair("Lc_AlL", "C.UTF-8")], None, None, true);
    assert_exact_var(&only_lc_all.vars, "LC_ALL", "C.UTF-8");
    assert_eq!(only_lc_all.get("LANG"), None);
}

#[tokio::test]
async fn real_git_bash_sees_canonical_uppercase_lang_lc_all_and_ci() {
    use crate::win32::{SpawnSpec, spawn_process, wait_process_handle};
    use std::io::Read;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let Ok(det) =
        crate::env::detect_bash(false, Duration::from_secs(5), CancellationToken::new()).await
    else {
        let _ = crate::shared::require_env_test(
            "real_git_bash_sees_canonical_uppercase_lang_lc_all_and_ci: Git Bash unavailable",
        );
        return;
    };

    let mut host: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("LANG")
                && !k.eq_ignore_ascii_case("LC_ALL")
                && !k.eq_ignore_ascii_case("CI")
                && !k.eq_ignore_ascii_case("NO_COLOR")
        })
        .collect();
    host.push(pair("lang", "en_US.UTF-8"));
    host.push(pair("lc_all", "C.UTF-8"));
    host.push(pair("ci", "verify-test"));
    host.push(pair("no_color", "1"));

    let built = build_child_env_from(&host, Some(&det), None, true);

    let exe = det.path;
    let env_vars = built.vars;
    let (code, stdout) = tokio::task::spawn_blocking(move || {
        let spec = SpawnSpec {
            executable: exe,
            args: vec![
                "-c".to_string(),
                r#"printf 'LANG=%s|LC_ALL=%s|CI=%s\n' "$LANG" "$LC_ALL" "$CI""#.to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: env_vars,
            has_stdin: false,
            merge_stderr: true,
            use_job: true,
        };
        let mut child = spawn_process(&spec).expect("spawn detected git-bash should succeed");
        let mut out = String::new();
        child.stdout.read_to_string(&mut out).unwrap();
        let exit_code = wait_process_handle(&child.process_handle).unwrap();
        (exit_code, out)
    })
    .await
    .expect("blocking bash probe task should not panic");

    assert_eq!(code, 0, "bash failed with output: {stdout:?}");
    assert_eq!(
        stdout.trim(),
        "LANG=en_US.UTF-8|LC_ALL=C.UTF-8|CI=verify-test"
    );
}

proptest::proptest! {
    #[test]
    fn child_env_scrubbing_respects_preserved_names_and_filters_url_credentials(
        generated in "[a-z0-9]{8,30}",
        scrub in proptest::bool::ANY,
        preserve in proptest::bool::ANY,
        lower_key in proptest::bool::ANY,
    ) {
        let key = if lower_key { "build_token" } else { "BUILD_TOKEN" };
        let url = format!("https://user:{generated}@example.org/repo");
        let host = [
            pair("AGYRS_SHELL_SCRUB_ENV", if scrub { "true" } else { "false" }),
            pair("AGYRS_SHELL_PRESERVE_ENV", if preserve { "BuIlD_ToKeN" } else { "" }),
            pair(key, &generated),
            pair("REPOSITORY_URL", &url),
            pair("TOKEN_TYPE", "Bearer"),
        ];
        let built = build_child_env_from(&host, None, None, false);
        proptest::prop_assert_eq!(built.get("BUILD_TOKEN"), (!scrub || preserve).then_some(generated.as_str()));
        proptest::prop_assert_eq!(built.get("REPOSITORY_URL"), (!scrub).then_some(url.as_str()));
        proptest::prop_assert_eq!(built.get("TOKEN_TYPE"), Some("Bearer"));
        let filtered = usize::from(scrub) + usize::from(scrub && !preserve);
        proptest::prop_assert_eq!(built.scrubbed_credentials.len(), filtered);
    }
}
