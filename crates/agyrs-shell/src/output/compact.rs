//! Host-injected build/test output compaction contract and shared budget fitting
//! helpers (`options.verify_compact`) for `exec`, `exec_batch`, `job_wait`, and `log_read`.

use super::ansi::strip_ansi;
use super::channel::OutputChannel;
use super::encoding::{StreamEncoding, complete_utf8_end, decode_bytes_with_fallback};
use super::line_scan::RawReader;
use super::log_lines_fast::{DecodedLine, RetainedLine};
use super::sanitize::{detect_binary_decoded_text, format_binary_placeholder};
use crate::shared::limits::{MAX_PATTERN_LENGTH, OUTPUT_CAP_BYTES};
use crate::shared::preview::{clip_json_utf8_bytes, json_content_len};
use encoding_rs::Encoding;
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
    // Preserve the bytes and capture state that produced this selection across wire fits.
    #[serde(skip)]
    pub(crate) total_bytes: u64,
    #[serde(skip)]
    pub(crate) readable_bytes: u64,
    #[serde(skip)]
    pub(crate) log_truncated: bool,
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
    let enc = ch.read_encoding(encoding_override);
    decode_capture(
        ch,
        (limit, MAX_COMPACT_TAIL_BYTES),
        enc,
        None,
        enc.fallback_encoding(),
    )
}

type PreviewDecoder = fn(&[u8], bool, bool) -> String;

/// A BOM applies to both fragments. Default verification uses the same Shell
/// decoding policy as retained logs, including mixed UTF-8 and legacy lines.
pub(crate) fn capture_verify_preview(
    ch: &OutputChannel,
    limits: (usize, usize),
    custom: Option<PreviewDecoder>,
) -> (String, bool) {
    let enc = ch.encoding();
    let capture = decode_capture(ch, limits, enc, custom, enc.fallback_encoding());
    (capture.text, capture.gap.is_some())
}

fn decode_capture(
    ch: &OutputChannel,
    (head_cap, tail_cap): (usize, usize),
    enc: StreamEncoding,
    custom: Option<PreviewDecoder>,
    fallback: &'static Encoding,
) -> CapturedStream {
    let custom = custom.filter(|_| !enc.is_utf16());
    let decode = |bytes: &[u8], trim_start, trim_end| match custom {
        Some(decode) => decode(bytes, trim_start, trim_end),
        None => decode_bytes_with_fallback(bytes, enc, !trim_start, fallback),
    };
    let mut reader = RawReader::new(ch);
    let mut head = Vec::new();
    reader.read_into(0, head_cap, &mut head);
    if ch.total_bytes() <= head.len() as u64 {
        return CapturedStream {
            text: decode(&head, false, false),
            gap: None,
        };
    }
    let (offset, raw_tail) = ch.tail_raw_with_offset(tail_cap + 3);
    let (before, tail) = raw_tail.split_at(raw_tail.len().saturating_sub(tail_cap));
    let start = offset + before.len() as u64;
    if start <= head.len() as u64 {
        let overlap = head.len() - start as usize;
        head.extend_from_slice(&tail[overlap..]);
        return CapturedStream {
            text: decode(&head, false, false),
            gap: None,
        };
    }
    let mut tail_skip = 0;
    if enc.is_utf16() {
        head.truncate(super::encoding::complete_utf16_end(&head, enc));
        tail_skip = (start % 2) as usize;
        if let Some(pair) = tail.get(tail_skip..tail_skip + 2)
            && (0xdc..=0xdf).contains(&pair[enc.high_byte()])
        {
            tail_skip += 2;
        }
        tail_skip = tail_skip.min(tail.len());
    } else if enc == StreamEncoding::Gb18030 && custom.is_none() {
        head.truncate(gb18030_head_end(&head));
        tail_skip = gb18030_tail_skip(before, tail, start, &mut reader);
    } else if enc == StreamEncoding::Auto && custom.is_none() {
        head.truncate(utf8_head_end(&head, &mut reader, fallback));
        tail_skip = utf8_tail_skip(before, tail, start, &mut reader, fallback);
    }
    let skipped = start + tail_skip as u64 - head.len() as u64;
    let head_txt = decode(&head, false, true);
    let tail_txt = decode(&tail[tail_skip..], true, false);
    CapturedStream {
        text: format!("{head_txt}\n...[truncated {skipped} bytes]...\n{tail_txt}"),
        gap: Some(head.len() as u64..start + tail_skip as u64),
    }
}

/// Check the actual scalar crossing a cut when the adjacent bytes are still
/// available. A complete legacy character can also look like partial UTF-8.
fn utf8_head_end(head: &[u8], reader: &mut RawReader<'_>, fallback: &'static Encoding) -> usize {
    let end = complete_utf8_end(head);
    if end == head.len() {
        return end;
    }
    let line = head[..end]
        .rsplit(|&b| b == b'\n')
        .next()
        .unwrap_or_default();
    if std::str::from_utf8(line).is_err() {
        return head.len();
    }
    let mut probe = [0; 4];
    let n = reader.read_slice(end as u64, &mut probe);
    if let Err(err) = std::str::from_utf8(&probe[..n])
        && err.valid_up_to() == 0
        && (err.error_len().is_some() || prefer_legacy(line, &head[end..], fallback))
    {
        return head.len();
    }
    end
}

fn utf8_tail_skip(
    before: &[u8],
    tail: &[u8],
    start: u64,
    reader: &mut RawReader<'_>,
    fallback: &'static Encoding,
) -> usize {
    let skip = tail
        .iter()
        .take(3)
        .take_while(|&&b| b & 0xc0 == 0x80)
        .count();
    if skip == 0 {
        return 0;
    }
    let line = tail.split(|&b| b == b'\n').next().unwrap_or_default();
    if std::str::from_utf8(&line[skip..]).is_err() {
        return 0;
    }
    // A full tail ring may have lost its lookbehind. The spill can still have it.
    let mut probe = [0; 3];
    let n = start.min(3) as usize;
    let prefix = if before.len() < n && reader.read_slice(start - n as u64, &mut probe[..n]) == n {
        &probe[..n]
    } else {
        before
    };
    let lead = &prefix[complete_utf8_end(prefix)..];
    if lead.is_empty() && prefix.len() < n {
        if prefer_legacy(&line[skip..], line, fallback) {
            return 0;
        }
    } else if std::str::from_utf8(&[lead, &tail[..skip]].concat()).is_err() {
        return 0;
    }
    skip
}

// With no adjacent bytes or multibyte UTF-8 evidence, keep a valid legacy line.
fn prefer_legacy(rest: &[u8], raw: &[u8], fallback: &'static Encoding) -> bool {
    rest.is_ascii()
        && fallback
            .decode_without_bom_handling_and_without_replacement(raw)
            .is_some()
}

fn gb18030_head_end(head: &[u8]) -> usize {
    let line_start = head.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut pos = line_start;
    while pos < head.len() {
        let w = super::encoding::gb_char_width(head, pos);
        if w == 0 {
            break;
        }
        pos += w;
    }
    pos
}

fn gb18030_tail_skip(before: &[u8], tail: &[u8], start: u64, reader: &mut RawReader<'_>) -> usize {
    if tail.is_empty() {
        return 0;
    }
    let lookback = start.min(crate::shared::limits::OUTPUT_CAP_BYTES as u64) as usize;
    let mut prefix = Vec::new();
    let mut anchored = false;
    let mut anchor_slice: &[u8] = before;
    if let Some(lf) = before.iter().rposition(|&b| b == b'\n') {
        anchor_slice = &before[lf + 1..];
        anchored = true;
    } else if start == before.len() as u64 {
        anchored = true;
    } else if lookback > before.len() {
        let scan_start = start - lookback as u64;
        reader.read_into(scan_start, lookback, &mut prefix);
        if prefix.len() == lookback {
            if let Some(lf) = prefix.iter().rposition(|&b| b == b'\n') {
                anchor_slice = &prefix[lf + 1..];
                anchored = true;
            } else if scan_start == 0 {
                anchor_slice = &prefix;
                anchored = true;
            }
        }
    }
    if anchored {
        let tail_line = tail.split(|&b| b == b'\n').next().unwrap_or(tail);
        let seek = anchor_slice.len();
        let mut combined = Vec::with_capacity(seek + tail_line.len());
        combined.extend_from_slice(anchor_slice);
        combined.extend_from_slice(tail_line);
        let mut pos = 0;
        while pos < seek {
            let w = super::encoding::gb_char_width(&combined, pos);
            if w == 0 {
                break;
            }
            pos += w;
        }
        return pos.saturating_sub(seek).min(tail.len());
    }
    tail.iter()
        .position(|&b| b == b'\n')
        .map_or(0, |lf| (lf + 1).min(tail.len()))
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
    compact_channels_to_budget_if(args, |_, _| true, measure_wire_len)
}

/// Inspect decoded streams once before any rendering, even if the budget requires refitting.
pub(crate) fn compact_channels_to_budget_if(
    args: &CompactChannelsArgs<'_>,
    accept: impl FnOnce(&str, &str) -> bool,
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
    if !accept(&stdout_raw.text, &stderr_raw.text) {
        return None;
    }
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
    pub(super) tail_lines_start: Option<u64>,
    pub(super) binary_override: bool,
    pub(super) from_end: bool,
    pub(super) has_filter: bool,
    pub(super) strip_ansi: bool,
}

/// Retained lines for in-memory `tail_bytes` re-rendering without rescanning the log.
pub struct TailSelectionSnapshot {
    kept_lines: Vec<DecodedLine>,
    kept_matches: Vec<bool>,
    base: LineSelectResult,
    tail_lines_start: Option<u64>,
    binary_override: bool,
    from_end: bool,
    has_filter: bool,
    strip_ansi: bool,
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
            tail_lines_start: meta.tail_lines_start,
            binary_override: meta.binary_override,
            from_end: meta.from_end,
            has_filter: meta.has_filter,
            strip_ansi: meta.strip_ansi,
        }
    }

    /// The initial preview may have evicted whole lines before a smaller wire fit
    /// clips the head of the last line. Replay from the requested raw line boundary.
    pub(crate) fn replay_start(&self, page: &LineSelectResult) -> Option<u64> {
        self.tail_lines_start
            .filter(|_| page.selection_truncated)
            .or_else(|| {
                page.clipped_line_start
                    .map(|_| self.base.clipped_line_start.unwrap_or(self.base.offset))
            })
    }

    /// Re-render retained lines under a smaller `tail_bytes` budget purely in memory.
    pub fn render_for_tail_bytes(&self, tail_bytes: usize) -> LineSelectResult {
        if self.binary_override {
            return self.base.clone();
        }
        let limit = tail_bytes.clamp(1, OUTPUT_CAP_BYTES);
        let mut offset = self.base.offset;
        let mut next_visible_offset = self.base.next_visible_offset;
        let (mut text, mut selection_truncated, clipped_line_start, next_offset, match_count) =
            if self.from_end {
                let mut kept: VecDeque<(&str, RetainedLine)> =
                    VecDeque::with_capacity(self.kept_lines.len());
                let (mut bytes, mut clipped) = (0usize, self.base.selection_truncated);
                for (line, &matched) in self.kept_lines.iter().zip(&self.kept_matches) {
                    let (text, retained) = line.tail(limit, matched);
                    clipped |= retained.head_clipped;
                    while bytes + retained.size > limit
                        && let Some((_, removed)) = kept.pop_front()
                    {
                        bytes -= removed.size;
                        clipped = true;
                    }
                    bytes += retained.size;
                    kept.push_back((text, retained));
                }
                let start = kept.front().and_then(|(_, line)| {
                    offset = line.offset;
                    line.head_clipped.then_some(line.start)
                });
                let matches = if self.has_filter {
                    kept.iter().filter(|(_, line)| line.matched).count()
                } else {
                    0
                };
                let txt: String = kept.into_iter().map(|(s, ..)| s).collect();
                (txt, clipped, start, self.base.next_offset, matches)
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
            text = format_binary_placeholder(self.base.total_bytes, report);
            selection_truncated = true;
        }
        LineSelectResult {
            text,
            offset,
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
#[path = "compact_tests.rs"]
mod compact_capture_tests;
