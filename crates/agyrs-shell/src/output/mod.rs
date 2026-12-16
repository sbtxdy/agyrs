//! Output decoding, ANSI stripping, circular tail buffering, disk spilling,
//! character-aligned window paging, regex line selection, silence diagnosis,
//! and compact `log_read` continuation hints.

mod ansi;
mod channel;
mod checks;
mod compact;
mod digest;
mod digest_outline;
mod encoding;
mod git_bash_path;
mod line_scan;
mod log_lines;
mod log_lines_fast;
mod read_hint;
mod sanitize;
mod silence;
mod spill;
mod tail_ring;
mod terminal_line;
mod window_read;

pub(crate) use ansi::{
    AnsiMode, AnsiState, VisibleText, has_ansi_introducer, strip_ansi, visible_line_with_byte_map,
};
pub use channel::ChannelConfig;
pub(crate) use channel::{OutputChannel, RawByteTap, SpillReadLease};
pub use checks::{CheckBackend, CheckCapture, CheckFuture, CheckRequest, PendingCheck};
#[cfg(test)]
pub(crate) use compact::capture_channel_for_compact;
pub use compact::{BuildOutputCompactor, CompactCommandInput};
pub(crate) use compact::{
    CompactChannelsArgs, MISSING_COMPACTOR_WARN, capture_verify_preview,
    compact_channels_to_budget, compact_channels_to_budget_if, shrink_summary_with,
};
pub(crate) use digest::{DigestChannelsArgs, digest_channels_to_budget};
pub(crate) use encoding::{
    StreamEncoding, bytes_through_text_with_fallback, decode_bytes, decode_bytes_with_fallback,
    decode_bytes_with_loss, legacy_fallback_encoding_name, starts_with_utf8_bom,
};
pub(crate) use git_bash_path::{failure_detail, git_bash_path_hint};
pub(crate) use line_scan::{RawReader, index_at_byte, rewind_to_line_start, strip_line_ending};
pub(crate) use log_lines::{
    LineSelectParams, TailSelectionSnapshot, compile_log_pattern, select_log_lines,
    select_log_lines_from, select_log_lines_with_snapshot,
};
pub(crate) use read_hint::{
    ReadHintArgs, ReadHintHandle, build_read_hint, screen_page_bytes_for_budget_with_encoding,
};
pub(crate) use sanitize::detect_binary_stream;
pub(crate) use silence::{SilenceDiagnosis, probe_silence_with_elapsed};
pub(crate) use spill::{
    clean_spill_dir, clean_spill_dir_at, maybe_spawn_auto_spill_gc, write_command_script,
};
pub(crate) use terminal_line::render_terminal_line_streaming;
pub(crate) use window_read::ansi_state_at_with_fallback;
pub(crate) use window_read::{
    preview_head_and_tail, read_rendered_log_window, read_retained_tail_text,
    read_retained_tail_text_with_encoding, read_window, read_window_with_encoding,
    read_window_with_fallback, read_window_with_raw,
};

pub(crate) use agyrs_core::process::describe_fatal_exit_code;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_known_posix_and_windows_fatal_exit_codes() {
        assert!(describe_fatal_exit_code(Some(137)).is_some());
        assert!(describe_fatal_exit_code(Some(139)).is_some());
        assert!(describe_fatal_exit_code(Some(-1_073_741_502)).is_some());
        assert_eq!(describe_fatal_exit_code(Some(0)), None);
        assert_eq!(describe_fatal_exit_code(Some(1)), None);
        assert_eq!(describe_fatal_exit_code(None), None);
    }
}
