//! Authoritative server environment variable catalog, defaults and unified parsers.

use crate::shared::limits::{DEFAULT_PREVIEW_BYTES, MIN_PREVIEW_BYTES, OUTPUT_CAP_BYTES};
#[cfg(not(test))]
use std::sync::OnceLock;

pub const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

pub const BASH_SETTINGS: [&str; 2] = ["AGYRS_BASH", "AGYRS_SHELL_BASH"];

pub const SETTING_DESCRIPTIONS: [(&str, &str); 16] = [
    (BASH_SETTINGS[0], "Bash path"),
    (BASH_SETTINGS[1], "Deprecated alias for AGYRS_BASH"),
    (
        "AGYRS_SHELL_DEFAULT_CWD",
        "fallback workspace when the client provides no usable roots",
    ),
    (
        "AGYRS_SHELL_REQUIRE_CWD",
        "1 or true requires an absolute cwd without a workspace or configured fallback",
    ),
    (
        "AGYRS_SHELL_DEFAULT_PREVIEW_BYTES",
        "Default output preview per stream, 16384 bytes (1024-65536; 1024-9800 enables compact screen fit)",
    ),
    (
        "AGYRS_SHELL_OUTPUT_ENCODING",
        "legacy output encoding fallback",
    ),
    (
        "AGYRS_SHELL_COMPACT_DEFAULT",
        "1 or true enables compact JSON by default",
    ),
    (
        "AGYRS_SHELL_STRUCTURED_CONTENT",
        "0 or false omits duplicate structuredContent",
    ),
    (
        "AGYRS_SHELL_STRIP_ANSI",
        "0 or false preserves ANSI escapes",
    ),
    (
        "AGYRS_SHELL_PATHCONV",
        "1 or true enables MSYS path conversion",
    ),
    (
        "AGYRS_SHELL_KEEP_WINDOWSAPPS_ORDER",
        "1 or true keeps the host PATH order for WindowsApps",
    ),
    (
        "AGYRS_SHELL_SCRUB_ENV",
        "1 or true filters credential-shaped names from host child environments",
    ),
    (
        "AGYRS_SHELL_PRESERVE_ENV",
        "comma-separated exceptions to the credential filter (AGYRS_SHELL_SCRUB_ENV=1)",
    ),
    (
        "AGYRS_SHELL_DIRECT_SPAWN",
        "0 or false disables direct .exe/.cmd/.bat fast path",
    ),
    (
        "AGYRS_SHELL_HOST_APPROVAL_GATE",
        "0 or false disables the built-in high-risk command approval gate",
    ),
    (
        "AGYRS_SHELL_REDACT_OUTPUT",
        "0 or false disables secret redaction in shell output previews",
    ),
];

/// Unified boolean parser for all `AGYRS_SHELL_*` switches: accepts 1/true/yes/on and
/// 0/false/no/off case-insensitively with surrounding whitespace trimmed.
pub fn parse_bool_str(value: &str) -> Option<bool> {
    agyrs_core::env_flags::parse_env_bool("AGYRS_SHELL_SETTING", value).ok()
}

pub fn read_bool_env(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .and_then(|v| parse_bool_str(&v))
        .unwrap_or(default)
}

#[cfg(not(test))]
fn cached_bool_env(cell: &OnceLock<bool>, name: &str, default: bool) -> bool {
    *cell.get_or_init(|| read_bool_env(name, default))
}

#[cfg(test)]
fn cached_bool_env(_cell: &(), name: &str, default: bool) -> bool {
    read_bool_env(name, default)
}

pub fn is_compact_default_enabled() -> bool {
    #[cfg(not(test))]
    static CACHE: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    const CACHE: () = ();
    cached_bool_env(&CACHE, "AGYRS_SHELL_COMPACT_DEFAULT", true)
}

pub fn use_compact(explicit: Option<bool>) -> bool {
    explicit.unwrap_or_else(is_compact_default_enabled)
}

pub fn is_structured_content_enabled() -> bool {
    #[cfg(not(test))]
    static CACHE: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    const CACHE: () = ();
    cached_bool_env(&CACHE, "AGYRS_SHELL_STRUCTURED_CONTENT", true)
}

pub fn is_strip_ansi_default() -> bool {
    #[cfg(not(test))]
    static CACHE: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    const CACHE: () = ();
    cached_bool_env(&CACHE, "AGYRS_SHELL_STRIP_ANSI", true)
}

pub fn is_windowsapps_order_kept() -> bool {
    #[cfg(not(test))]
    static CACHE: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    const CACHE: () = ();
    cached_bool_env(&CACHE, "AGYRS_SHELL_KEEP_WINDOWSAPPS_ORDER", false)
}

pub fn is_cwd_required() -> bool {
    #[cfg(not(test))]
    static CACHE: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    const CACHE: () = ();
    cached_bool_env(&CACHE, "AGYRS_SHELL_REQUIRE_CWD", false)
}

pub fn is_env_scrubbing_enabled() -> bool {
    #[cfg(not(test))]
    static CACHE: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    const CACHE: () = ();
    cached_bool_env(&CACHE, "AGYRS_SHELL_SCRUB_ENV", false)
}

pub fn is_direct_spawn_enabled() -> bool {
    #[cfg(not(test))]
    static CACHE: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    const CACHE: () = ();
    cached_bool_env(&CACHE, "AGYRS_SHELL_DIRECT_SPAWN", true)
}

pub fn is_host_approval_gate_enabled() -> bool {
    #[cfg(not(test))]
    static CACHE: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    const CACHE: () = ();
    cached_bool_env(&CACHE, "AGYRS_SHELL_HOST_APPROVAL_GATE", true)
}

pub fn is_redact_output_enabled() -> bool {
    #[cfg(not(test))]
    static CACHE: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    const CACHE: () = ();
    cached_bool_env(&CACHE, "AGYRS_SHELL_REDACT_OUTPUT", true)
}

pub fn is_pathconv_enabled_from<'a, F>(get: F) -> bool
where
    F: Fn(&str) -> Option<&'a str>,
{
    if let Some(v) = get("AGYRS_SHELL_PATHCONV").and_then(parse_bool_str) {
        return v;
    }
    if let Some(no_pathconv) = get("MSYS_NO_PATHCONV").and_then(parse_bool_str) {
        return !no_pathconv;
    }
    false
}

fn read_trimmed_env(name: &str) -> String {
    std::env::var(name)
        .map(|v| v.trim().to_string())
        .unwrap_or_default()
}

pub fn configured_bash_path() -> Option<String> {
    BASH_SETTINGS
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
}

pub fn configured_default_cwd() -> String {
    read_trimmed_env("AGYRS_SHELL_DEFAULT_CWD")
}

pub fn parse_preview_bytes(raw: &str) -> usize {
    match raw.trim().parse::<f64>() {
        Ok(n) if n.is_finite() && n >= MIN_PREVIEW_BYTES as f64 => {
            (n.floor() as usize).min(OUTPUT_CAP_BYTES)
        }
        _ => DEFAULT_PREVIEW_BYTES,
    }
}

pub fn configured_preview_bytes() -> usize {
    #[cfg(not(test))]
    {
        static CACHE: OnceLock<usize> = OnceLock::new();
        *CACHE.get_or_init(|| {
            std::env::var("AGYRS_SHELL_DEFAULT_PREVIEW_BYTES")
                .map(|v| parse_preview_bytes(&v))
                .unwrap_or(DEFAULT_PREVIEW_BYTES)
        })
    }
    #[cfg(test)]
    {
        std::env::var("AGYRS_SHELL_DEFAULT_PREVIEW_BYTES")
            .map(|v| parse_preview_bytes(&v))
            .unwrap_or(DEFAULT_PREVIEW_BYTES)
    }
}

pub fn configured_output_encoding() -> String {
    read_trimmed_env("AGYRS_SHELL_OUTPUT_ENCODING")
}

pub fn active_setting_names() -> Vec<&'static str> {
    SETTING_DESCRIPTIONS
        .iter()
        .filter_map(|(name, _)| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .map(|_| *name)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bools_symmetrically() {
        assert_eq!(parse_bool_str("1"), Some(true));
        assert_eq!(parse_bool_str(" TRUE "), Some(true));
        assert_eq!(parse_bool_str("yes"), Some(true));
        assert_eq!(parse_bool_str("On"), Some(true));
        assert_eq!(parse_bool_str("0"), Some(false));
        assert_eq!(parse_bool_str("False"), Some(false));
        assert_eq!(parse_bool_str("no"), Some(false));
        assert_eq!(parse_bool_str("Off"), Some(false));
        assert_eq!(parse_bool_str(""), None);
        assert_eq!(parse_bool_str("banana"), None);
        assert_eq!(SETTING_DESCRIPTIONS.len(), 16);
        assert!(is_host_approval_gate_enabled());
        assert!(is_redact_output_enabled());
    }

    #[test]
    fn clamps_preview_bytes() {
        assert_eq!(parse_preview_bytes("4096"), 4096);
        assert_eq!(parse_preview_bytes("512"), DEFAULT_PREVIEW_BYTES);
        assert_eq!(parse_preview_bytes("999999"), OUTPUT_CAP_BYTES);
        assert_eq!(parse_preview_bytes("nan"), DEFAULT_PREVIEW_BYTES);
    }

    #[test]
    fn resolves_pathconv_precedence() {
        assert!(is_pathconv_enabled_from(|k| match k {
            "AGYRS_SHELL_PATHCONV" => Some("true"),
            "MSYS_NO_PATHCONV" => Some("1"),
            _ => None,
        }));
        assert!(!is_pathconv_enabled_from(|k| match k {
            "AGYRS_SHELL_PATHCONV" => Some("0"),
            "MSYS_NO_PATHCONV" => Some("0"),
            _ => None,
        }));
        assert!(is_pathconv_enabled_from(|k| match k {
            "MSYS_NO_PATHCONV" => Some("0"),
            _ => None,
        }));
        assert!(!is_pathconv_enabled_from(|_| None));
    }

    #[test]
    fn shell_bool_env_vars_match_setting_descriptions() {
        use std::collections::BTreeSet;

        let documented_bools: BTreeSet<&str> = SETTING_DESCRIPTIONS
            .iter()
            .filter_map(|(name, desc)| {
                (desc.starts_with("1 or true ") || desc.starts_with("0 or false ")).then_some(*name)
            })
            .collect();
        let enforced_bools: BTreeSet<&str> = agyrs_core::env_flags::SHELL_BOOL_ENV_VARS
            .iter()
            .copied()
            .collect();
        assert_eq!(
            documented_bools, enforced_bools,
            "boolean settings in SETTING_DESCRIPTIONS must stay in sync with SHELL_BOOL_ENV_VARS"
        );
    }
}
