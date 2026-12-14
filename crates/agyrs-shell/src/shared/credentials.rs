//! Shared credential environment variable classification (used by env scrubbing and audit).

use regex::Regex;
use std::sync::LazyLock;

const SAFE_CLOUD_CONFIG: &[&str] = &[
    "AWS_PAGER",
    "MAX_TOKEN_LENGTH",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_CA_BUNDLE",
    "GOOGLE_CHROME_BIN",
    "AZURE_CONFIG_DIR",
    "HF_DATASETS_CACHE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_PROFILE",
    "AWS_STS_REGIONAL_ENDPOINTS",
    "OPENAI_BASE_URL",
    "ANTHROPIC_BASE_URL",
    "GEMINI_BASE_URL",
    "DEEPSEEK_BASE_URL",
    "AZURE_OPENAI_ENDPOINT",
    "AWS_ENDPOINT_URL",
    "OPENAI_MODEL",
    "ANTHROPIC_MODEL",
    "GEMINI_MODEL",
    "DEEPSEEK_MODEL",
    "MAX_TOKENS",
    "TOKEN_COUNT",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_REGION",
    "GCP_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AZURE_DEFAULTS_GROUP",
    "AZURE_DEFAULTS_LOCATION",
    "HF_HOME",
    "HF_HUB_CACHE",
    "HF_ENDPOINT",
    "HF_HUB_OFFLINE",
];

const EXPLICIT_SECRET_NAMES: &[&str] = &[
    "PGPASSWORD",
    "MYSQL_PWD",
    "SSHPASS",
    "REDISCLI_AUTH",
    "AUTHORIZATION",
    "PROXY_AUTHORIZATION",
    "DOCKER_AUTH_CONFIG",
    "SESSION_COOKIE",
];

static SECRET_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(^|_)(API_?KEYS?|TOKENS?|SECRETS?|PASSWORDS?|PASSWD|CREDENTIALS?|PRIVATE_?KEYS?|CLIENT_?SECRETS?|DATABASE_URL|REDIS_URL|PAT|AUTH|OAUTH)($|_)")
        .expect("valid static secret name regex")
});

static SECRET_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|_)PASS$|_PWD$|PASSPHRASE|(?:PASSWORD|PASSWD|APIKEY|AUTHTOKEN|ACCESSTOKEN|REFRESHTOKEN|CLIENTSECRET|PRIVATEKEY)$")
        .expect("valid static secret suffix regex")
});

static VENDOR_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(AWS|OPENAI|ANTHROPIC|GEMINI|GOOGLE|GCP|AZURE|DEEPSEEK|COHERE|MISTRAL|GROQ|PERPLEXITY|REPLICATE|HF)_")
        .expect("valid static vendor prefix regex")
});

static VENDOR_SECRET_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"_(?:KEYS?|KEY_ID|KEYFILE(?:_JSON)?|CONNECTION_STRING|SAS|SIGNATURE|CERTIFICATE|SERVICE_ACCOUNT(?:_JSON)?|AUTHORIZATION|COOKIE)$")
        .expect("valid static vendor secret suffix regex")
});

static LOCAL_SERVICE_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^[a-z][a-z0-9+.-]*://(?:localhost|127\.0\.0\.1|\[::1\])(?::[0-9]+)?(?:/[^@?#;\s]*)?$",
    )
    .expect("valid loopback service URL regex")
});

static URL_CREDENTIALS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]*://[^ \t\r\n'"/?#@]+@[^ \t\r\n'"/?#]+"#)
        .expect("valid static URL credentials regex")
});

fn to_screaming_snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut prev: Option<char> = None;
    for ch in name.chars() {
        if ch == '-' {
            out.push('_');
            prev = Some('_');
            continue;
        }
        if let Some(p) = prev
            && (p.is_ascii_lowercase() || p.is_ascii_digit())
            && ch.is_ascii_uppercase()
        {
            out.push('_');
        }
        out.push(ch.to_ascii_uppercase());
        prev = Some(ch);
    }
    out
}

/// Name-only audit and preview redaction stays conservative even for public child settings.
pub fn is_credential_name(name: &str) -> bool {
    matches_credential_name(name, false)
}

fn matches_credential_name(name: &str, child_env: bool) -> bool {
    // Only these exact underscore names are public; hyphenated or camel-case variants stay filtered.
    if name.eq_ignore_ascii_case("TOKEN_EXPIRES_IN")
        || name.eq_ignore_ascii_case("TOKEN_TYPE")
        || name.eq_ignore_ascii_case("AWS_DEFAULT_OUTPUT")
    {
        return false;
    }
    let upper = to_screaming_snake(name);
    if SAFE_CLOUD_CONFIG.contains(&upper.as_str()) {
        return false;
    }
    upper.starts_with("ANTIGRAVITY_")
        || EXPLICIT_SECRET_NAMES.contains(&upper.as_str())
        || SECRET_NAME_RE.is_match(&upper)
        || SECRET_SUFFIX_RE.is_match(&upper)
        || (VENDOR_PREFIX_RE.is_match(&upper)
            && (!child_env
                || upper == "AWS_DEFAULT_OUTPUT"
                || VENDOR_SECRET_SUFFIX_RE.is_match(&upper)))
}

/// The caller handles mandatory host isolation and explicit preserve lists before this check.
pub fn should_scrub_env(name: &str, value: &str) -> bool {
    if has_url_credentials(value) {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        "DATABASE_URL" | "REDIS_URL" => !LOCAL_SERVICE_URL_RE.is_match(value),
        "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "FTP_PROXY" => value.contains('@'),
        "SSH_AUTH_SOCK" | "AZURE_SUBSCRIPTION_ID" | "AZURE_TENANT_ID" | "OPENAI_ORG_ID" => false,
        _ if upper.starts_with("NEXT_PUBLIC_") => false,
        _ => matches_credential_name(name, true),
    }
}

pub fn has_url_credentials(value: &str) -> bool {
    value.contains("://") && value.contains('@') && URL_CREDENTIALS_RE.is_match(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_scrubbing_distinguishes_vendor_settings_from_credentials() {
        for name in [
            "SSH_AUTH_SOCK",
            "hf_home",
            "HF_ENDPOINT",
            "AWS_REGION",
            "AWS_PROFILE",
            "AWS_RETRY_MODE",
            "AZURE_SUBSCRIPTION_ID",
            "AZURE_TENANT_ID",
            "OPENAI_ORG_ID",
            "GOOGLE_CLOUD_LOCATION",
            "NEXT_PUBLIC_MAPS_API_KEY",
        ] {
            assert!(!should_scrub_env(name, "public-setting"), "{name}");
            assert!(
                should_scrub_env(name, "https://sample@proxy.invalid"),
                "{name}"
            );
        }
        for name in [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "AZURE_STORAGE_CONNECTION_STRING",
            "AZURE_STORAGE_KEY",
            "OPENAI_ORG_ID_API_KEY",
            "hfToken",
            "myAuthToken",
            "PROXY_AUTHORIZATION",
            "ANTIGRAVITY_SESSION",
            "awsDefaultOutput",
        ] {
            assert!(should_scrub_env(name, "synthetic"), "{name}");
            assert!(is_credential_name(name), "{name}");
        }
        assert!(is_credential_name("NEXT_PUBLIC_MAPS_API_KEY"));
        assert!(is_credential_name("AWS_RETRY_MODE"));
    }

    #[test]
    fn local_service_urls_keep_credentials_and_remote_dsns_out_of_children() {
        for (name, value) in [
            ("DATABASE_URL", "postgres://localhost:5432/example"),
            ("database_url", "mysql://[::1]/example"),
            ("REDIS_URL", "redis://127.0.0.1:6379/0"),
            ("https_proxy", "http://proxy.invalid:8080"),
            ("ALL_PROXY", "socks5://localhost:1080"),
        ] {
            assert!(!should_scrub_env(name, value), "{name}");
        }
        for (name, value) in [
            ("DATABASE_URL", "postgres://localhost.invalid/example"),
            (
                "DATABASE_URL",
                "postgres://localhost/app?password=synthetic",
            ),
            ("DATABASE_URL", "postgres://sample@localhost/app"),
            ("REDIS_URL", "redis://127.0.0.1@remote.invalid"),
            ("REDIS_URL", "redis://remote.invalid:6379"),
            ("HTTP_PROXY", "sample@proxy.invalid:8080"),
            ("ALL_PROXY", "socks5://sample@localhost:1080"),
        ] {
            assert!(should_scrub_env(name, value), "{name}");
        }
        assert!(is_credential_name("DATABASE_URL"));
        assert!(is_credential_name("REDIS_URL"));
    }

    #[test]
    fn preserves_public_config_names_only_on_exact_underscore_spelling() {
        assert!(!is_credential_name("TOKEN_EXPIRES_IN"));
        assert!(!is_credential_name("token_type"));
        assert!(!is_credential_name("AWS_DEFAULT_OUTPUT"));
        assert!(is_credential_name("TOKEN-EXPIRES-IN"));
        assert!(is_credential_name("tokenType"));
        assert!(is_credential_name("awsDefaultOutput"));
    }

    #[test]
    fn filters_known_secret_patterns_and_allows_safe_cloud_config() {
        assert!(is_credential_name("OPENAI_API_KEY"));
        assert!(is_credential_name("DOCKER_AUTH_CONFIG"));
        assert!(is_credential_name("SESSION_COOKIE"));
        assert!(is_credential_name("PROXY_AUTHORIZATION"));
        assert!(is_credential_name("myAuthToken"));
        assert!(is_credential_name("GITHUB_PAT"));
        assert!(is_credential_name("NPM_CONFIG__AUTH"));
        assert!(is_credential_name("OAUTH_CLIENT_ID"));
        assert!(is_credential_name("DB_PWD"));
        assert!(!is_credential_name("GIT_AUTHOR_NAME"));
        assert!(!is_credential_name("GIT_AUTHOR_EMAIL"));
        assert!(!is_credential_name("NODE_PATH"));
        assert!(!is_credential_name("PATHEXT"));
        assert!(!is_credential_name("PWD"));
        assert!(!is_credential_name("OLDPWD"));
        assert!(!is_credential_name("COOKIE_DOMAIN"));
        assert!(!is_credential_name("AWS_REGION"));
        assert!(!is_credential_name("OPENAI_MODEL"));
        for name in [
            "GEMINI_MODEL",
            "DEEPSEEK_MODEL",
            "DEEPSEEK_BASE_URL",
            "AZURE_OPENAI_ENDPOINT",
            "GOOGLE_CLOUD_REGION",
        ] {
            assert!(!is_credential_name(name));
            assert!(is_credential_name(&format!("{name}_API_KEY")));
        }
    }

    #[test]
    fn detects_url_embedded_credentials_without_false_positives() {
        assert!(has_url_credentials("http://user:pass@proxy.internal:8080"));
        assert!(has_url_credentials(
            "postgres://admin:s3cr3t@db.local:5432/app"
        ));
        assert!(has_url_credentials(
            "https://ghp_token@github.com/org/repo.git"
        ));
        assert!(!has_url_credentials("http://proxy.internal:8080"));
        assert!(!has_url_credentials(
            "https://example.com/users/alice@example.com"
        ));
        assert!(!has_url_credentials(
            "https://example.com?email=alice@example.com"
        ));
        assert!(!has_url_credentials("alice@example.com"));
        assert!(!has_url_credentials("mailto:alice@example.com"));
    }

    #[test]
    fn filters_antigravity_host_env_without_touching_agyrs_vars() {
        for secret in [
            "ANTIGRAVITY_TOKEN",
            "ANTIGRAVITY_SESSION",
            "antigravity_api_key",
            "Antigravity_Foo",
            "antigravity-token",
        ] {
            assert!(
                is_credential_name(secret),
                "expected ANTIGRAVITY_* secret match: {secret}"
            );
        }
        for safe in [
            "AGYRS_SHELL_BASH",
            "AGYRS_PLUGIN_DATA",
            "AGYRS_HOST_PROFILE",
            "AGYRS_CUSTOM_SETTING",
        ] {
            assert!(
                !is_credential_name(safe),
                "AGYRS_* config var must not be treated as credential: {safe}"
            );
        }

        let host = vec![
            ("AGYRS_SHELL_SCRUB_ENV".to_string(), "1".to_string()),
            (
                "ANTIGRAVITY_SESSION".to_string(),
                "ag-session-secret-999".to_string(),
            ),
            (
                "AGYRS_SHELL_BASH".to_string(),
                r"C:\Git\usr\bin\bash.exe".to_string(),
            ),
            ("AGYRS_CUSTOM".to_string(), "keep".to_string()),
        ];
        let scrubbed = crate::env::build_child_env_from(&host, None, None, false);
        assert_eq!(scrubbed.get("ANTIGRAVITY_SESSION"), None);
        assert!(
            scrubbed
                .scrubbed_credentials
                .iter()
                .any(|k| k == "ANTIGRAVITY_SESSION")
        );
        assert_eq!(
            scrubbed.get("AGYRS_SHELL_BASH"),
            Some(r"C:\Git\usr\bin\bash.exe")
        );
        assert_eq!(scrubbed.get("AGYRS_CUSTOM"), Some("keep"));

        let host_unscrubbed = vec![(
            "ANTIGRAVITY_SESSION".to_string(),
            "ag-session-secret-999".to_string(),
        )];
        let unscrubbed = crate::env::build_child_env_from(&host_unscrubbed, None, None, false);
        assert_eq!(unscrubbed.get("ANTIGRAVITY_SESSION"), None);
    }
}
