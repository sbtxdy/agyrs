//! Hard budget ceilings and runtime limits (SSOT).

/// Inline UTF-8 byte ceiling for unidentified MCP clients.
pub const DEFAULT_INLINE_MAX_BYTES: usize = 9_800;
pub const ANTIGRAVITY_INLINE_MAX_BYTES: usize = 10_200;
pub const CODEX_INLINE_MAX_BYTES: usize = 16 * 1024;
pub const READ_SOFT_BYTES: usize = 24 * 1024;
const READ_HARD_BYTES: usize = 32 * 1024;
const OUTPUT_DEDUP: &str = "AGYRS_OUTPUT_DEDUP";
const READ_EXPAND: &str = "AGYRS_READ_EXPAND";
pub const MIN_INLINE_MAX_BYTES: usize = 1_024;
pub const MAX_INLINE_MAX_BYTES: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostKind {
    Generic,
    Antigravity,
    Codex,
}

impl HostKind {
    pub const fn inline_default(self) -> usize {
        match self {
            Self::Codex => CODEX_INLINE_MAX_BYTES,
            Self::Antigravity => ANTIGRAVITY_INLINE_MAX_BYTES,
            Self::Generic => DEFAULT_INLINE_MAX_BYTES,
        }
    }

    pub fn parse_override(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Antigravity),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }

    fn identify(client: &str) -> Self {
        for word in client.split(|ch: char| !ch.is_ascii_alphanumeric()) {
            if word.eq_ignore_ascii_case("codex") {
                return Self::Codex;
            }
            if word.eq_ignore_ascii_case("antigravity") || word.eq_ignore_ascii_case("agy") {
                return Self::Antigravity;
            }
        }
        Self::Generic
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HostProfile {
    pub kind: HostKind,
    pub inline_max_bytes: usize,
}

impl HostProfile {
    /// The profile supplies defaults. Each output switch can override it independently.
    pub fn adaptive(self) -> bool {
        self.kind != HostKind::Generic && adaptive_output_enabled().unwrap_or(false)
    }

    fn output_flag(self, name: &str, plugin_default: bool) -> bool {
        if self.kind == HostKind::Generic {
            return false;
        }
        match crate::env_flags::read_optional_env_bool(name) {
            Ok(Some(enabled)) => enabled,
            Ok(None) => self.adaptive() || (plugin_default && output_profile_is_unset()),
            // MCP and schema reject invalid settings at startup. Embedded users fail closed.
            Err(_) => false,
        }
    }

    pub fn deduplicate_text(self) -> bool {
        self.kind == HostKind::Codex && self.output_flag(OUTPUT_DEDUP, false)
    }

    pub fn read_soft_bytes(self, name: &str) -> Option<usize> {
        (name == "read_slices"
            && self.inline_max_bytes > READ_SOFT_BYTES
            && self.output_flag(READ_EXPAND, false))
        .then_some(READ_SOFT_BYTES)
    }

    pub fn for_tool(self, name: &str) -> Self {
        self.with_tool_budget(name, false)
    }

    /// Explicit host previews reproduce the plugin defaults without changing process state.
    pub fn for_plugin_tool(kind: HostKind, name: &str) -> Self {
        Self::from_kind(kind, read_env_inline_max_bytes()).with_tool_budget(name, true)
    }

    fn with_tool_budget(mut self, name: &str, plugin_default: bool) -> Self {
        // Antigravity clips at 10 KiB. Explicit limits take precedence on every host.
        if name == "read_slices"
            && self.kind == HostKind::Codex
            && self.output_flag(READ_EXPAND, plugin_default)
            && read_env_inline_max_bytes().is_none()
        {
            self.inline_max_bytes = READ_HARD_BYTES;
        }
        self
    }

    pub fn environment_override() -> Option<Self> {
        let kind = HostKind::parse_override(&std::env::var("AGYRS_HOST_PROFILE").ok()?)?;
        Some(Self::from_kind(kind, read_env_inline_max_bytes()))
    }

    pub fn resolve(client_name: &str) -> Self {
        Self::from_settings(
            client_name,
            std::env::var("AGYRS_HOST_PROFILE").ok().as_deref(),
            read_env_inline_max_bytes(),
        )
    }

    fn from_settings(client: &str, profile: Option<&str>, limit: Option<usize>) -> Self {
        let kind = profile
            .and_then(HostKind::parse_override)
            .unwrap_or_else(|| HostKind::identify(client));
        Self::from_kind(kind, limit)
    }

    fn from_kind(kind: HostKind, limit: Option<usize>) -> Self {
        Self {
            kind,
            inline_max_bytes: clamp_inline_max_bytes(limit.unwrap_or(kind.inline_default())),
        }
    }
}

pub fn validate_output_settings() -> Result<(), String> {
    adaptive_output_enabled()?;
    crate::env_flags::validate_bool_env_vars(&[OUTPUT_DEDUP, READ_EXPAND])
}

fn output_profile_is_unset_value(value: Option<&std::ffi::OsStr>) -> bool {
    match value {
        None => true,
        Some(raw) => raw.to_str().is_some_and(|text| text.trim().is_empty()),
    }
}

fn output_profile_is_unset() -> bool {
    output_profile_is_unset_value(std::env::var_os("AGYRS_OUTPUT_PROFILE").as_deref())
}

pub fn adaptive_output_enabled() -> Result<bool, &'static str> {
    match std::env::var("AGYRS_OUTPUT_PROFILE") {
        Err(std::env::VarError::NotPresent) => Ok(false),
        Ok(value) if value.trim().is_empty() => Ok(false),
        Ok(value) if value.trim().eq_ignore_ascii_case("adaptive") => Ok(true),
        _ => Err("AGYRS_OUTPUT_PROFILE must be adaptive or unset."),
    }
}

/// Hard UTF-8 byte budget for SessionStart workspace snapshots.
pub const MAX_SNAPSHOT_BYTES: usize = 3_600;

/// Default timeout (ms) for read-only Git inspection during workspace snapshots.
pub const DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS: u64 = 1_500;

/// Total MCP tool call execution budget in seconds (host aborts at 180 s).
pub const MCP_CALL_BUDGET_SEC: u64 = 150;

/// Default and minimum timeout (ms) and compacted character budget for `verify` commands.
pub const MIN_VERIFY_TIMEOUT_MS: u64 = 1_000;
pub const DEFAULT_VERIFY_TIMEOUT_MS: u64 = 60_000;
pub const MAX_VERIFY_TIMEOUT_MS: u64 = MCP_CALL_BUDGET_SEC * 1_000;
pub const DEFAULT_VERIFY_TIMEOUT_SEC: u64 = 60;
pub const MIN_VERIFY_MAX_CHARS: usize = 300;
pub const DEFAULT_VERIFY_MAX_CHARS: usize = 6_000;

/// Minimum `max_chars` floors for `batch_search`, `quick_outline`, and `agyrs-analyze` tools.
pub const DEFAULT_SEARCH_MIN_MAX_CHARS: usize = 500;
pub const MIN_SLICE_MAX_CHARS: usize = 64;
pub const DEFAULT_OUTLINE_MIN_MAX_CHARS: usize = 1_000;
pub const DEFAULT_ANALYZE_MIN_MAX_CHARS: usize = 1_000;

fn clamp_inline_max_bytes(raw: usize) -> usize {
    raw.clamp(MIN_INLINE_MAX_BYTES, MAX_INLINE_MAX_BYTES)
}

fn read_env_inline_max_bytes() -> Option<usize> {
    let raw = std::env::var("AGYRS_MAX_INLINE_BYTES").ok()?;
    let parsed = raw.trim().parse::<usize>().ok()?;
    Some(clamp_inline_max_bytes(parsed))
}

pub fn resolve_inline_max_bytes(override_default: Option<usize>) -> usize {
    match override_default {
        Some(bytes) => read_env_inline_max_bytes().unwrap_or_else(|| clamp_inline_max_bytes(bytes)),
        None => HostProfile::resolve("").inline_max_bytes,
    }
}

pub fn compute_max_verify_chars_upper(inline_max_bytes: usize) -> usize {
    inline_max_bytes
        .saturating_sub(1_300)
        .max(MIN_VERIFY_MAX_CHARS)
}

pub fn compute_default_max_chars(inline_max_bytes: usize, min_floor: usize) -> (usize, usize) {
    let cap = inline_max_bytes.max(1);
    let min_chars = min_floor.min(cap);
    let default_chars = cap.saturating_sub(500).clamp(min_chars, cap);
    (min_chars, default_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_defaults_and_explicit_overrides() {
        let codex = HostProfile::from_settings("codex-mcp-client", None, None);
        assert_eq!(codex.kind, HostKind::Codex);
        assert_eq!(codex.inline_max_bytes, 16_384);
        let agy = HostProfile::from_settings("Antigravity CLI", None, None);
        assert_eq!(agy.kind, HostKind::Antigravity);
        assert_eq!(agy.inline_max_bytes, ANTIGRAVITY_INLINE_MAX_BYTES);
        assert_eq!(
            HostProfile::from_settings("notcodex", None, None).kind,
            HostKind::Generic
        );
        let forced = HostProfile::from_settings("Codex", Some("generic"), Some(200_000));
        assert_eq!(forced.kind, HostKind::Generic);
        assert_eq!(forced.inline_max_bytes, MAX_INLINE_MAX_BYTES);
        assert_eq!(
            HostProfile::from_settings("agy", Some("Codex"), Some(4096)).inline_max_bytes,
            4096
        );
    }

    #[test]
    fn clamps_inline_limits() {
        assert_eq!(clamp_inline_max_bytes(100), MIN_INLINE_MAX_BYTES);
        assert_eq!(clamp_inline_max_bytes(9_800), 9_800);
        assert_eq!(clamp_inline_max_bytes(200_000), MAX_INLINE_MAX_BYTES);
        assert_eq!(compute_max_verify_chars_upper(9_800), 8_500);
        assert_eq!(compute_max_verify_chars_upper(1_024), 300);
        assert_eq!(
            compute_default_max_chars(9_800, DEFAULT_SEARCH_MIN_MAX_CHARS),
            (500, 9_300)
        );
        assert_eq!(
            compute_default_max_chars(9_800, DEFAULT_OUTLINE_MIN_MAX_CHARS),
            (1_000, 9_300)
        );
        assert_eq!(
            compute_default_max_chars(400, DEFAULT_SEARCH_MIN_MAX_CHARS),
            (400, 400)
        );
    }

    #[test]
    fn empty_or_whitespace_output_profile_counts_as_unset() {
        use std::ffi::OsStr;
        assert!(output_profile_is_unset_value(None));
        assert!(output_profile_is_unset_value(Some(OsStr::new(""))));
        assert!(output_profile_is_unset_value(Some(OsStr::new("  \t "))));
        assert!(!output_profile_is_unset_value(Some(OsStr::new("adaptive"))));
        assert!(!output_profile_is_unset_value(Some(OsStr::new("invalid"))));
    }
}
