//! Hard budget ceilings and runtime limits (SSOT).

/// Inline UTF-8 byte ceiling for MCP tool responses.
/// Keeps responses safely below Antigravity's ~10 KB inline truncation cutoff.
pub const DEFAULT_INLINE_MAX_BYTES: usize = 9_800;
pub const MIN_INLINE_MAX_BYTES: usize = 1_024;
pub const MAX_INLINE_MAX_BYTES: usize = 65_536;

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
    let raw = std::env::vars()
        .find(|(k, _)| k.eq_ignore_ascii_case("AGYRS_MAX_INLINE_BYTES"))
        .map(|(_, v)| v)?;
    let parsed = raw.trim().parse::<usize>().ok()?;
    Some(clamp_inline_max_bytes(parsed))
}

pub fn resolve_inline_max_bytes(override_default: Option<usize>) -> usize {
    if let Some(env_val) = read_env_inline_max_bytes() {
        return env_val;
    }
    override_default
        .map(clamp_inline_max_bytes)
        .unwrap_or(DEFAULT_INLINE_MAX_BYTES)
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
}
