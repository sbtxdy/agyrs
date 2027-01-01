//! Canonical execution, job, output and protocol limits (SSOT).

pub const MIN_TIMEOUT_MS: u64 = 1_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const MAX_TIMEOUT_MS: u64 = 3_600_000;

/// Ceiling for one foreground call: must return before the Antigravity host call deadline.
pub const FOREGROUND_MS: u64 = 120_000;
pub const QUEUE_FLOOR_MS: u64 = 250;
pub const MAX_CONCURRENCY: usize = 8;
pub const INLINE_VERIFY_CONCURRENCY: usize = 1;
pub const MAX_INLINE_VERIFY_STREAM_BYTES: usize = 8 * 1024 * 1024;

pub const MAX_BACKGROUND_JOBS: usize = 16;
pub const MAX_ACTIVE_PROCESSES: usize = 32;
pub const MAX_RETAINED_JOBS: usize = 64;
pub const SPILL_CAP_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_RETAINED_SPILL_BYTES: u64 = 256 * 1024 * 1024;
pub const SPILL_TOTAL_CAP_BYTES: u64 = 512 * 1024 * 1024;

pub const DEFAULT_JOB_WAIT_MS: u64 = 30_000;
pub const MAX_JOB_WAIT_MS: u64 = 120_000;
pub const KILL_SETTLE_WAIT_MS: u64 = 2_400;

pub const MAX_GRACEFUL_MS: u64 = 15_000;
pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 15_000;
pub const HEARTBEAT_MS: u64 = 5_000;
pub const MIN_HEARTBEAT_INTERVAL_MS: u64 = 3_000;
pub const PROMPT_SILENCE_MS: u64 = 4_000;
pub const KILL_GRACE_MS: u64 = 1_500;
pub const EXIT_DRAIN_MS: u64 = 250;
pub const EXIT_DRAIN_HARD_CAP_MS: u64 = 2_000;
pub const SPILL_FLUSH_TIMEOUT_MS: u64 = 5_000;
pub const SPAWN_PATH_CHECK_MS: u64 = 300;
pub const AUDIT_MAX_BYTES: u64 = 5 * 1024 * 1024;

pub const OUTPUT_CAP_BYTES: usize = 64 * 1024;
pub const CHANNEL_MEMORY_CAP_BYTES: usize = 512 * 1024;
pub const DEFAULT_PREVIEW_BYTES: usize = 16 * 1024;
pub const MIN_PREVIEW_BYTES: usize = 1_024;
pub const FAILURE_TAIL_BYTES: usize = 8 * 1024;
pub const COMPACT_SCREEN_BYTES: usize = 4_096;
pub const DEFAULT_PLUGIN_COMPACT_SCREEN_BYTES: usize =
    agyrs_core::limits::ANTIGRAVITY_INLINE_MAX_BYTES;

/// Multi-job wait and kill have to return up to 16 outcomes together.
/// For a single receipt or a paged batch, reserve 576 encoded bytes for
/// the status, control or log handle and cursor, plus the MCP envelope.
pub(crate) const fn minimum_receipt_bytes(multi_job: bool) -> usize {
    if multi_job {
        agyrs_core::limits::MIN_INLINE_MAX_BYTES
    } else {
        agyrs_core::budget::MCP_TOOL_RESULT_ENVELOPE_OVERHEAD_BYTES + 576
    }
}

pub const CWD_PROBE_TIMEOUT_MS: u64 = 2_500;
pub const ROOTS_TIMEOUT_MS: u64 = 2_500;
pub const ROOTS_CACHE_TTL_MS: u64 = 3_000;
/// Extended roots cache TTL for verified client roots when the client advertises
/// `capabilities.roots.listChanged: true`.
pub const ROOTS_LIST_CHANGED_CACHE_TTL_MS: u64 = 60_000;

pub const MAX_STDIN_BYTES: usize = 1024 * 1024;
pub const MAX_CLI_REQUEST_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TAIL_LINES: usize = 1_000;
pub const MAX_CONTEXT_LINES: usize = 20;
pub const MAX_PATTERN_LENGTH: usize = 4_096;
pub(crate) const MAX_ITEM_NAME_UTF16: usize = 64;
pub const MAX_REGEX_LINE: usize = 256 * 1024;
pub const MAX_MATCHES_CAP: usize = 1_000;
pub const MAX_ABORT_TEXT_ITEMS: usize = 16;
pub const MAX_BATCH_COMMANDS: usize = 16;
pub const MAX_PORT: u16 = 65_535;

pub const RUNTIME_NAMES: [&str; 3] = ["bash", "pwsh", "python"];
