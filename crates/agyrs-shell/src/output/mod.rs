//! Output decoding, ANSI stripping, circular tail buffering, disk spilling,
//! character-aligned window paging, regex line selection, silence diagnosis,
//! and compact `log_read` continuation hints.

mod ansi;
mod channel;
mod compact;
mod digest;
mod digest_outline;
mod encoding;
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

pub use ansi::{AnsiMode, AnsiState, VisibleText, strip_ansi, visible_line_with_byte_map};
pub use channel::{ChannelConfig, OutputChannel, RawByteTap};
pub use compact::{
    BuildOutputCompactor, CompactChannelsArgs, CompactCommandInput, capture_channel_for_compact,
    capture_channel_for_compact_with_encoding, compact_channels_to_budget,
    shrink_verify_summary_with,
};
pub use digest::{
    DigestChannelsArgs, DigestKind, classify_and_digest, digest_channels_to_budget, digest_text,
    shrink_digest_with,
};
pub use encoding::{
    StreamEncoding, bytes_through_text, bytes_through_text_with_fallback, decode_bytes,
    decode_bytes_with_fallback, legacy_fallback_encoding, legacy_fallback_encoding_name,
    starts_with_utf8_bom, starts_with_utf16_bom,
};
pub use line_scan::{
    RawReader, index_at_byte, newline_backward, newline_forward, rewind_to_line_start,
    strip_line_ending,
};
pub use log_lines::{
    LineSelectParams, TailSelectionSnapshot, compile_log_pattern, select_log_lines,
    select_log_lines_with_snapshot,
};
pub use read_hint::{
    ReadHintArgs, ReadHintHandle, build_read_hint, screen_page_bytes_for_budget,
    screen_page_bytes_for_budget_with_encoding,
};
pub use sanitize::{
    BinaryStreamReport, collapse_bare_cr, detect_binary_decoded_text, detect_binary_stream,
    format_binary_placeholder, has_bare_cr,
};
pub use silence::{SilenceDiagnosis, probe_silence, probe_silence_with_elapsed};
pub use spill::{
    SpillCleanReport, clean_orphaned_spill_dir, clean_spill_dir, clean_spill_dir_at,
    write_command_script,
};
pub use terminal_line::{
    has_terminal_cursor_control, render_terminal_line, render_terminal_line_streaming,
};
pub(crate) use window_read::ansi_state_at_with_fallback;
pub use window_read::{
    ansi_state_at, preview_head_and_tail, read_retained_tail_text,
    read_retained_tail_text_with_encoding, read_window, read_window_with_encoding,
    read_window_with_raw,
};

pub use agyrs_core::process::describe_fatal_exit_code;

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
