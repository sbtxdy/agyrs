pub mod credentials;
pub mod error_code;
pub mod limits;
pub mod present;
pub mod preview;
pub mod schemas;
pub mod settings;
pub mod tools;
pub mod win_path;

pub const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_GIT_SHA: &str = env!("AGYRS_BUILD_GIT_SHA");
pub const BUILD_GIT_DIRTY: &str = env!("AGYRS_BUILD_GIT_DIRTY");
pub const BUILD_PROFILE: &str = env!("AGYRS_BUILD_PROFILE");
pub const BUILD_TARGET: &str = env!("AGYRS_BUILD_TARGET");
pub const WSL_PROBE_PY: &str = include_str!("../../assets/wsl-probe.py");
pub const WSL_COMMAND_PY: &str = include_str!("../../assets/wsl-command.py");

/// Parsed compile-time git dirty indicator (`None` when built outside a git repository).
pub fn build_git_dirty_bool() -> Option<bool> {
    match BUILD_GIT_DIRTY {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Structured compile-time build provenance JSON exposed by `agyrs-shell --build-info`.
pub fn build_info_json() -> serde_json::Value {
    serde_json::json!({
        "name": PACKAGE_NAME,
        "version": PACKAGE_VERSION,
        "git_sha": BUILD_GIT_SHA,
        "git_dirty": build_git_dirty_bool(),
        "profile": BUILD_PROFILE,
        "target": BUILD_TARGET,
    })
}

/// Deserialize `null` or missing JSON fields as `T::default()` while keeping strict type checking.
pub(crate) fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(<Option<T> as serde::Deserialize>::deserialize(deserializer)?.unwrap_or_default())
}
/// Default `true` helper for Serde `#[serde(default = "...")]` fields.
pub(crate) const fn default_true() -> bool {
    true
}

/// Deserialize `null` or missing JSON fields as `true` while keeping strict boolean checking.
pub(crate) fn deserialize_null_default_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(<Option<bool> as serde::Deserialize>::deserialize(deserializer)?.unwrap_or(true))
}

#[cfg(test)]
fn env_truthy(name: &str) -> bool {
    std::env::var(name).is_ok_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
    })
}

/// Gate environment-dependent tests without silently skipping in CI.
/// Panics when `CI` or `AGYRS_REQUIRE_ENV_TESTS=1` is active; logs `[SKIP]` and returns
/// `false` locally so developers can tell skipped tests apart from executed assertions.
#[cfg(test)]
pub(crate) fn require_env_test(reason: &str) -> bool {
    if env_truthy("CI") || env_truthy("AGYRS_REQUIRE_ENV_TESTS") {
        panic!("required environment for test is unavailable: {reason}");
    }
    eprintln!("[SKIP] {reason}");
    false
}
