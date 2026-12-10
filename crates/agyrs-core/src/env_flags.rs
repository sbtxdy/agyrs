//! Fail-closed boolean environment variable parser shared across `agyrs` crates.

/// Shell-engine boolean environment switches validated at startup.
pub const SHELL_BOOL_ENV_VARS: &[&str] = &[
    "AGYRS_SHELL_SCRUB_ENV",
    "AGYRS_SHELL_REQUIRE_CWD",
    "AGYRS_SHELL_COMPACT_DEFAULT",
    "AGYRS_SHELL_STRUCTURED_CONTENT",
    "AGYRS_SHELL_STRIP_ANSI",
    "AGYRS_SHELL_PATHCONV",
    "AGYRS_SHELL_KEEP_WINDOWSAPPS_ORDER",
    "AGYRS_SHELL_DIRECT_SPAWN",
    "AGYRS_SHELL_HOST_APPROVAL_GATE",
    "AGYRS_SHELL_REDACT_OUTPUT",
];

/// App / code-engine boolean environment switches validated at startup.
pub const APP_BOOL_ENV_VARS: &[&str] = &[
    "AGYRS_HOT_RELOAD",
    "AGYRS_SESSION_IPC",
    "AGYRS_NO_IPC",
    "AGYRS_ALLOW_OUTSIDE_CWD",
    "AGYRS_INDEX_DISK_CACHE",
    "AGYRS_LSP_DISABLE",
    "AGYRS_MCP_APPS",
];

/// Parses a boolean environment variable value fail-closed.
///
/// Accepts `1`, `true`, `yes`, `on` (true) and `0`, `false`, `no`, `off` (false),
/// trimmed and ASCII case-insensitive. Any other value returns an explicit error.
pub fn parse_env_bool(name: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!(
            "Invalid boolean value {raw:?} for {name}. Expected 1/true/yes/on or 0/false/no/off."
        )),
    }
}

/// Reads an optional boolean environment variable (`None` when unset or whitespace-empty).
pub fn read_optional_env_bool(name: &str) -> Result<Option<bool>, String> {
    match std::env::var(name) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                Ok(None)
            } else {
                parse_env_bool(name, &raw).map(Some)
            }
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!(
            "Invalid non-UTF-8 value for boolean environment variable {name}."
        )),
    }
}

/// Validates every named boolean environment variable when present and non-empty.
pub fn validate_bool_env_vars(names: &[&str]) -> Result<(), String> {
    for name in names {
        let _ = read_optional_env_bool(name)?;
    }
    Ok(())
}

/// Returns `true` when `name` is present and trimmed ASCII-case-insensitively matches
/// `1`, `true`, `yes`, or `on`. Unset, empty, `0`, `false`, `no`, `off`, or non-boolean values return `false`.
pub fn env_var_is_truthy(name: &str) -> bool {
    matches!(read_optional_env_bool(name), Ok(Some(true)))
}

/// Returns `true` unless `AGYRS_MCP_APPS` explicitly parses to `false` (`0`/`false`/`no`/`off`).
pub fn is_mcp_apps_enabled() -> bool {
    !matches!(read_optional_env_bool("AGYRS_MCP_APPS"), Ok(Some(false)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_env_bool_accepts_canonical_values_and_rejects_invalid() {
        for truthy in ["1", "true", " TRUE ", "yes", "YES", "on", " On "] {
            assert_eq!(parse_env_bool("TEST_VAR", truthy), Ok(true));
        }
        for falsy in ["0", "false", " FALSE ", "no", "NO", "off", " Off "] {
            assert_eq!(parse_env_bool("TEST_VAR", falsy), Ok(false));
        }
        for bad in ["", "   ", "banana", "2", "y", "truee"] {
            let err = parse_env_bool("TEST_VAR", bad).unwrap_err();
            assert!(err.contains("TEST_VAR"), "{err}");
            assert!(err.contains("1/true/yes/on"), "{err}");
        }
        assert!(!env_var_is_truthy("AGYRS_DEFINITELY_UNSET_ENV_FLAG_TEST"));
    }
}
