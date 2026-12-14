//! Host-injected build/test output compaction contract and shared budget fitting
//! helpers (`options.verify_compact`) for `exec`, `exec_batch`, `job_wait`, and `log_read`.

use super::ansi::strip_ansi;
use super::channel::OutputChannel;
use super::encoding::{StreamEncoding, decode_bytes};
use super::log_lines_fast::DecodedLine;
use super::sanitize::{detect_binary_decoded_text, format_binary_placeholder};
use crate::shared::limits::{MAX_PATTERN_LENGTH, OUTPUT_CAP_BYTES};
use crate::shared::preview::{clip_json_utf8_bytes, json_content_len};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;

/// Parameters controlling line selection and filtering over an `OutputChannel`.
#[derive(Debug, Clone)]
pub struct LineSelectParams {
    pub filter_regex: Option<Regex>,
    pub tail_lines: Option<usize>,
    pub tail_bytes: Option<usize>,
    pub context_lines: usize,
    pub max_matches: usize,
    pub offset: Option<u64>,
    pub strip_ansi: bool,
    pub encoding: Option<StreamEncoding>,
}

impl Default for LineSelectParams {
    fn default() -> Self {
        Self {
            filter_regex: None,
            tail_lines: None,
            tail_bytes: None,
            context_lines: 0,
            max_matches: 100,
            offset: None,
            strip_ansi: true,
            encoding: None,
        }
    }
}

/// Output and pagination cursors returned by `select_log_lines`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineSelectResult {
    pub text: String,
    pub offset: u64,
    pub next_offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_visible_offset: Option<usize>,
    pub match_count: usize,
    pub selection_truncated: bool,
    pub long_lines_skipped: usize,
    pub clipped_line_start: Option<u64>,
    pub spill_error: Option<String>,
}

/// Validate and compile a log filter regular expression (linear-time Rust `regex`).
pub fn compile_log_pattern(pattern: &str, case_insensitive: bool) -> Result<Regex, String> {
    let utf16_len = pattern.encode_utf16().count();
    if pattern.is_empty() || utf16_len > MAX_PATTERN_LENGTH {
        return Err(format!(
            "log regex must be a string of 1 to {MAX_PATTERN_LENGTH} characters."
        ));
    }
    let validated = RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .build()
        .map_err(|e| format!("log regex: {e}"))?;
    if case_insensitive {
        let wrapped = format!("(?i:{pattern})");
        if let Ok(re) = RegexBuilder::new(&wrapped).build() {
            return Ok(re);
        }
    }
    Ok(validated)
}

const MAX_COMPACT_TAIL_BYTES: usize = 64 * 1024;
const DEFAULT_VERIFY_SUMMARY_BYTES: usize = 3_600;
const MIN_VERIFY_SUMMARY_BYTES: usize = 320;
pub(crate) const MISSING_COMPACTOR_WARN: &str =
    "options.verify_compact requires the unified agyrs binary; returning standard preview.";

/// Raw captured command output passed to an injected [`BuildOutputCompactor`].
pub struct CompactCommandInput<'a> {
    pub stdout: &'a str,
    pub stderr: &'a str,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cwd: &'a Path,
    pub max_bytes: usize,
}

/// Optional host-injected compactor used when `options.verify_compact` is enabled.
pub trait BuildOutputCompactor: Send + Sync {
    fn compact(&self, input: &CompactCommandInput<'_>) -> Option<String>;

    fn checks(&self) -> Option<&dyn super::checks::CheckBackend> {
        None
    }
}

/// Stream channels and execution metadata supplied to [`compact_channels_to_budget`].
pub struct CompactChannelsArgs<'a> {
    pub stdout: &'a OutputChannel,
    pub stderr: &'a OutputChannel,
    pub merge_stderr: bool,
    pub include_stdout: bool,
    pub include_stderr: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cwd: &'a Path,
    pub compactor: &'a dyn BuildOutputCompactor,
    pub screen_budget: Option<usize>,
    pub encoding: Option<StreamEncoding>,
}

/// Capture bounded head+tail UTF-8 output from an [`OutputChannel`] for [`BuildOutputCompactor`].
#[cfg(test)]
pub fn capture_channel_for_compact(ch: &OutputChannel) -> String {
    capture_stream(ch, None).text
}

#[derive(Default)]
pub(super) struct CapturedStream {
    pub(super) text: String,
    gap: Option<std::ops::Range<u64>>,
}

pub(super) fn coverage_note(stdout: &CapturedStream, stderr: &CapturedStream) -> String {
    let mut coverage = String::new();
    for (name, stream) in [("stdout", stdout), ("stderr", stderr)] {
        if let Some(gap) = &stream.gap {
            use std::fmt::Write;
            let _ = writeln!(
                coverage,
                "[{name} bytes {}..{} not scanned]",
                gap.start, gap.end
            );
        }
    }
    coverage
}

pub(super) fn capture_stream(
    ch: &OutputChannel,
    encoding_override: Option<StreamEncoding>,
) -> CapturedStream {
    if ch.total_bytes() == 0 {
        return CapturedStream::default();
    }
    let total = ch.total_bytes();
    // A retained spill can contain the first diagnostic between the in-memory head and tail.
    // Keep the same bounded capture as standalone verification, reserving room for the tail.
    let cap = crate::shared::limits::MAX_INLINE_VERIFY_STREAM_BYTES;
    let limit = if total > cap as u64 {
        cap - MAX_COMPACT_TAIL_BYTES
    } else {
        cap
    };
    let mut head = Vec::new();
    crate::output::RawReader::new(ch).read_into(0, limit, &mut head);
    let enc = encoding_override.unwrap_or_else(|| ch.encoding());
    if ch.total_bytes() <= head.len() as u64 {
        return CapturedStream {
            text: decode_bytes(&head, enc, true),
            gap: None,
        };
    }
    let (start, tail) = ch.tail_raw_with_offset(MAX_COMPACT_TAIL_BYTES);
    if start <= head.len() as u64 {
        let overlap = head.len() - start as usize;
        head.extend_from_slice(&tail[overlap..]);
        return CapturedStream {
            text: decode_bytes(&head, enc, true),
            gap: None,
        };
    }
    let skipped = start - head.len() as u64;
    let head_txt = decode_bytes(&head, enc, true);
    let skip_tail_byte =
        usize::from(enc == StreamEncoding::Utf16Le && start % 2 == 1 && !tail.is_empty());
    let tail_txt = decode_bytes(&tail[skip_tail_byte..], enc, false);
    CapturedStream {
        text: format!("{head_txt}\n...[truncated {skipped} bytes]...\n{tail_txt}"),
        gap: Some(head.len() as u64..start + skip_tail_byte as u64),
    }
}

pub(super) fn capture_stream_pair(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    include_stdout: bool,
    include_stderr: bool,
    encoding: Option<StreamEncoding>,
    strip_ansi_out: bool,
) -> (CapturedStream, CapturedStream) {
    let capture_one = |ch: &OutputChannel, enabled: bool| {
        if !enabled {
            return CapturedStream::default();
        }
        let mut captured = capture_stream(ch, encoding);
        if strip_ansi_out {
            captured.text = strip_ansi(&captured.text);
        }
        captured
    };
    (
        capture_one(stdout, include_stdout),
        capture_one(stderr, include_stderr),
    )
}

/// Render a summary or digest with `coverage` prepended and shrink `max_bytes` up to 3 times if
/// `measure_wire_len(&candidate)` exceeds the target compact envelope.
pub(super) fn fit_summary_to_screen_budget(
    screen_budget: Option<usize>,
    coverage: &str,
    mut render: impl FnMut(usize) -> Option<String>,
    mut measure_wire_len: impl FnMut(&str) -> usize,
) -> Option<String> {
    let initial_cap = match screen_budget {
        Some(budget) => {
            let upper = budget.saturating_sub(384).max(MIN_VERIFY_SUMMARY_BYTES);
            ((budget * 70) / 100).clamp(MIN_VERIFY_SUMMARY_BYTES, upper)
        }
        None => DEFAULT_VERIFY_SUMMARY_BYTES,
    };

    let mut render_with_coverage = |max_bytes: usize| -> Option<String> {
        let mut body = render(max_bytes.saturating_sub(coverage.len()))?;
        body.insert_str(0, coverage);
        Some(body)
    };

    let mut summary = render_with_coverage(initial_cap)?;
    if let Some(budget) = screen_budget {
        // Reserve ~384 bytes for `log_id`/`job_id`, `read_hint`, and envelope JSON overhead.
        let target_envelope = budget.saturating_sub(384).max(MIN_VERIFY_SUMMARY_BYTES);
        let mut probe_cap = initial_cap;
        for _ in 0..3 {
            let wire_len = measure_wire_len(&summary);
            if wire_len <= target_envelope || probe_cap <= MIN_VERIFY_SUMMARY_BYTES {
                break;
            }
            let ratio = target_envelope as f64 / wire_len.max(1) as f64;
            probe_cap = ((probe_cap as f64) * ratio * 0.90)
                .floor()
                .max(MIN_VERIFY_SUMMARY_BYTES as f64) as usize;
            if let Some(smaller) = render_with_coverage(probe_cap) {
                summary = smaller;
            } else {
                break;
            }
        }
    }
    Some(summary)
}

/// Invoke `args.compactor` on captured streams and shrink `max_bytes` up to 3 times if
/// `measure_wire_len(&candidate)` exceeds the target compact envelope.
pub fn compact_channels_to_budget(
    args: &CompactChannelsArgs<'_>,
    measure_wire_len: impl FnMut(&str) -> usize,
) -> Option<String> {
    let (stdout_raw, stderr_raw) = capture_stream_pair(
        args.stdout,
        args.stderr,
        args.include_stdout,
        !args.merge_stderr && args.include_stderr,
        args.encoding,
        false,
    );
    let coverage = coverage_note(&stdout_raw, &stderr_raw);
    fit_summary_to_screen_budget(
        args.screen_budget,
        &coverage,
        |max_bytes| {
            args.compactor.compact(&CompactCommandInput {
                stdout: &stdout_raw.text,
                stderr: &stderr_raw.text,
                exit_code: args.exit_code,
                timed_out: args.timed_out,
                cwd: args.cwd,
                max_bytes,
            })
        },
        measure_wire_len,
    )
}

/// Secondary safety trim for `verify_summary` or `digest` after `log_id`/`read_hint`/`hint` fields
/// have been attached, returning `Some(next_opt)` if `summary` was clipped or cleared to fit `budget`.
pub fn shrink_summary_with(
    summary: &str,
    budget: usize,
    mut measure_wire_len: impl FnMut(Option<&str>) -> usize,
) -> Option<Option<String>> {
    let mut current: Option<String> = None;
    let mut changed = false;
    for _ in 0..4 {
        let active = current.as_deref().unwrap_or(summary);
        let cur = measure_wire_len(Some(active));
        if cur <= budget {
            break;
        }
        let overshoot = cur - budget;
        let new_cap = json_content_len(active).saturating_sub(overshoot + 16);
        if new_cap <= 32 {
            return Some(None);
        }
        let (clipped, did_clip) = clip_json_utf8_bytes(active, new_cap);
        if !did_clip {
            break;
        }
        current = Some(clipped);
        changed = true;
    }
    changed.then_some(current)
}

pub(super) struct SnapshotMeta {
    pub(super) base: LineSelectResult,
    pub(super) binary_override: bool,
    pub(super) from_end: bool,
    pub(super) has_filter: bool,
    pub(super) strip_ansi: bool,
    pub(super) total_bytes: u64,
}

/// Retained lines for in-memory `tail_bytes` re-rendering without rescanning the log.
pub struct TailSelectionSnapshot {
    kept_lines: Vec<DecodedLine>,
    kept_matches: Vec<bool>,
    base: LineSelectResult,
    binary_override: bool,
    from_end: bool,
    has_filter: bool,
    strip_ansi: bool,
    total_bytes: u64,
}

impl TailSelectionSnapshot {
    pub(super) fn new(
        kept_lines: Vec<DecodedLine>,
        kept_matches: Vec<bool>,
        meta: SnapshotMeta,
    ) -> Self {
        Self {
            kept_lines,
            kept_matches,
            base: meta.base,
            binary_override: meta.binary_override,
            from_end: meta.from_end,
            has_filter: meta.has_filter,
            strip_ansi: meta.strip_ansi,
            total_bytes: meta.total_bytes,
        }
    }

    /// Re-render retained lines under a smaller `tail_bytes` budget purely in memory.
    pub fn render_for_tail_bytes(&self, tail_bytes: usize) -> LineSelectResult {
        if self.binary_override {
            return self.base.clone();
        }
        let limit = tail_bytes.clamp(1, OUTPUT_CAP_BYTES);
        let mut next_visible_offset = self.base.next_visible_offset;
        let (mut text, mut selection_truncated, clipped_line_start, next_offset, match_count) =
            if self.from_end {
                let mut kept = VecDeque::with_capacity(self.kept_lines.len());
                let (mut bytes, mut clipped) = (0usize, self.base.selection_truncated);
                for line in &self.kept_lines {
                    let (vf, sz, hc) = line.clip_tail_to_limit(limit);
                    clipped |= hc;
                    while !kept.is_empty() && bytes + sz > limit {
                        bytes = bytes.saturating_sub(kept.pop_front().map_or(0, |(_, _, s, _)| s));
                        clipped = true;
                    }
                    kept.push_back((&line.visible.text[vf..], line.start, sz, hc));
                    bytes += sz;
                }
                let start = kept.front().and_then(|&(_, s, _, hc)| hc.then_some(s));
                let txt: String = kept.into_iter().map(|(s, ..)| s).collect();
                (
                    txt,
                    clipped,
                    start,
                    self.base.next_offset,
                    self.base.match_count,
                )
            } else {
                let (mut txt, mut bytes, mut matches, mut clipped) =
                    (String::new(), 0usize, 0usize, self.base.selection_truncated);
                let mut next = self.base.next_offset;
                for (idx, line) in self.kept_lines.iter().enumerate() {
                    let span = line.forward_byte_span();
                    if bytes >= limit || (bytes > 0 && span > (limit - bytes) as u64) {
                        next = self.base.offset.max(line.begin);
                        next_visible_offset = None;
                        clipped = true;
                        break;
                    }
                    let rem = (limit - bytes) as u64;
                    let (slice, consumed, resume) = line.slice_forward(rem);
                    txt.push_str(slice);
                    bytes += consumed;
                    matches += usize::from(self.kept_matches.get(idx).copied().unwrap_or(false));
                    if let Some(cursor) = resume {
                        next = self.base.offset.max(cursor.raw);
                        next_visible_offset = cursor.visible;
                        clipped = true;
                        break;
                    }
                }
                let mc = if self.has_filter { matches } else { 0 };
                (txt, clipped, None, next, mc)
            };
        if self.strip_ansi
            && let Some(report) = detect_binary_decoded_text(&text)
        {
            text = format_binary_placeholder(self.total_bytes, report);
            selection_truncated = true;
        }
        LineSelectResult {
            text,
            next_offset,
            next_visible_offset,
            match_count,
            selection_truncated,
            clipped_line_start,
            ..self.base.clone()
        }
    }
}

#[cfg(test)]
mod compact_capture_tests {
    use super::*;
    use crate::output::ChannelConfig;

    #[test]
    fn compact_and_digest_disclose_only_actual_gaps() {
        struct Compactor;
        impl BuildOutputCompactor for Compactor {
            fn compact(&self, _input: &CompactCommandInput<'_>) -> Option<String> {
                Some("test summary".to_string())
            }
        }
        let ch = OutputChannel::with_config(ChannelConfig {
            memory_cap: 16,
            tail_capacity: 8,
            spill_cap: 16,
            ..ChannelConfig::default()
        });
        let empty = OutputChannel::with_config(ChannelConfig::default());
        let digest_args = super::super::DigestChannelsArgs {
            stdout: &ch,
            stderr: &empty,
            include_stdout: true,
            include_stderr: true,
            merge_stderr: false,
            screen_budget: Some(1200),
            encoding: None,
            strip_ansi: false,
        };
        assert!(super::super::digest_channels_to_budget(&digest_args, str::len).is_none());
        assert!(capture_channel_for_compact(&empty).is_empty());
        ch.push(&[b'x'; 128]);
        ch.finish();
        let args = CompactChannelsArgs {
            stdout: &ch,
            stderr: &empty,
            merge_stderr: false,
            include_stdout: true,
            include_stderr: true,
            exit_code: Some(0),
            timed_out: false,
            cwd: Path::new("."),
            compactor: &Compactor,
            screen_budget: Some(1200),
            encoding: None,
        };
        let summary = compact_channels_to_budget(&args, str::len).unwrap();
        let digest = super::super::digest_channels_to_budget(&digest_args, str::len).unwrap();
        for result in [summary, digest] {
            assert!(
                result.starts_with("[stdout bytes 16..120 not scanned]\n"),
                "{result}"
            );
        }
        ch.remove_spill_file();
    }
    #[test]
    fn bounded_spill_capture_retains_middle_diagnostic() {
        let ch = OutputChannel::with_config(ChannelConfig::default());
        ch.push(&vec![b'x'; 600 * 1024]);
        ch.push(b"\nerror: middle diagnostic\n");
        ch.push(&vec![b'x'; 128 * 1024]);
        ch.finish();
        let text = capture_channel_for_compact(&ch);
        assert!(
            text.contains("error: middle diagnostic"),
            "middle lost in capture"
        );
        assert!(!text.contains("...[truncated"));
        ch.remove_spill_file();
    }
}
