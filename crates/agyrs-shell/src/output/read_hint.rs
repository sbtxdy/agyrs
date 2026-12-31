//! Compact `log_read` continuation hints and per-screen page size estimation.

use crate::output::channel::OutputChannel;
use crate::output::encoding::{StreamEncoding, complete_utf16_end, decode_bytes};
use crate::shared::limits::COMPACT_SCREEN_BYTES;
use crate::shared::settings::is_strip_ansi_default;
use serde_json::{Map, Value, json};

/// Maximum payload bytes reserved for stream text within one compact screen.
/// Keeps at least 1 KiB headroom for metadata/read_hint while preserving exact 3,072 B at 4 KiB.
fn body_budget_cap(screen_budget: usize) -> usize {
    screen_budget
        .saturating_sub(1_024)
        .max(screen_budget.saturating_mul(3) / 4)
}
const SAMPLE_SCAN_BYTES: usize = 4096;
/// Safety margin (`108 / 100` = +8%) applied on top of measured JSON escape expansion.
const ESCAPE_SAFETY_NUM: u128 = 108;
const ESCAPE_SAFETY_DEN: u128 = 100;

/// Handle identifier targeted by a `log_read` continuation hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadHintHandle {
    JobId(String),
    LogId(String),
}

/// Inputs used to construct an actionable `log_read {...}` continuation hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadHintArgs {
    pub handle: ReadHintHandle,
    pub include_stdout: bool,
    pub include_stderr: bool,
    pub stdout_offset: Option<u64>,
    pub stderr_offset: Option<u64>,
    /// When tail line selection clipped the head of the first returned stdout line,
    /// jump directly to its original byte start instead of `stdout_offset`.
    pub stdout_clipped_line_start: Option<u64>,
    /// When tail line selection clipped the head of the first returned stderr line,
    /// jump directly to its original byte start instead of `stderr_offset`.
    pub stderr_clipped_line_start: Option<u64>,
    /// Suggested `options.tail_bytes` page size; defaults to `COMPACT_SCREEN_BYTES`.
    pub page_bytes: Option<usize>,
    /// Effective rendering mode, including any override of the host default.
    pub strip_ansi: bool,
    /// Optional `filter_regex` pattern preserved when paging/fitting filtered reads.
    pub filter_regex: Option<String>,
    /// Optional `case_sensitive` flag preserved alongside `filter_regex`.
    pub case_sensitive: Option<bool>,
    /// Optional `context_lines` count preserved alongside `filter_regex`.
    pub context_lines: Option<usize>,
    /// Optional `max_matches` cap preserved alongside `filter_regex`.
    pub max_matches: Option<usize>,
    /// Optional `encoding` override preserved when paging re-decoded logs.
    pub encoding: Option<StreamEncoding>,
}

impl ReadHintArgs {
    pub(crate) fn for_streams(
        handle: ReadHintHandle,
        (include_stdout, include_stderr): (bool, bool),
        offsets: (Option<u64>, Option<u64>),
        clipped: (Option<u64>, Option<u64>),
        page_bytes: Option<usize>,
        strip_ansi: bool,
    ) -> Self {
        Self {
            handle,
            include_stdout,
            include_stderr,
            stdout_offset: include_stdout.then_some(offsets.0).flatten(),
            stderr_offset: include_stderr.then_some(offsets.1).flatten(),
            stdout_clipped_line_start: include_stdout.then_some(clipped.0).flatten(),
            stderr_clipped_line_start: include_stderr.then_some(clipped.1).flatten(),
            page_bytes,
            strip_ansi,
            filter_regex: None,
            case_sensitive: None,
            context_lines: None,
            max_matches: None,
            encoding: None,
        }
    }

    /// Attach an explicit `encoding` override so follow-up `log_read` hints preserve it.
    pub(crate) fn with_encoding(mut self, encoding: Option<StreamEncoding>) -> Self {
        self.encoding = encoding;
        self
    }

    /// Attach active regex-filter options so follow-up `log_read` hints preserve them.
    pub(crate) fn with_filter(
        mut self,
        filter_regex: Option<&str>,
        case_sensitive: Option<bool>,
        context_lines: Option<usize>,
        max_matches: Option<usize>,
    ) -> Self {
        if let Some(pat) = filter_regex {
            self.filter_regex = Some(pat.to_string());
            self.case_sensitive = case_sensitive;
            self.context_lines = context_lines;
            self.max_matches = max_matches;
        }
        self
    }
}

fn estimated_json_content_bytes(text: &str) -> usize {
    // Reserve one extra byte per replacement character in a lossy sample.
    text.chars()
        .map(|ch| agyrs_core::budget::json_char_escaped_len(ch) + usize::from(ch == '\u{FFFD}'))
        .sum()
}

fn channel_expansion_ratio(
    ch: &OutputChannel,
    encoding_override: Option<StreamEncoding>,
) -> (u128, u128) {
    let sample = ch.memory_head_range(0, SAMPLE_SCAN_BYTES);
    let effective_encoding = ch.read_encoding(encoding_override);
    if effective_encoding.is_utf16() {
        if sample.is_empty() {
            return (1, 1);
        }
        let aligned = &sample[..complete_utf16_end(&sample, effective_encoding)];
        if aligned.is_empty() {
            return (2, 1);
        }
        let decoded = decode_bytes(aligned, effective_encoding, true);
        let base = aligned.len() as u128;
        let num = (estimated_json_content_bytes(&decoded) as u128) * ESCAPE_SAFETY_NUM;
        let den = base * ESCAPE_SAFETY_DEN;
        return if num <= den { (1, 1) } else { (num, den) };
    }

    let text = match std::str::from_utf8(&sample) {
        Ok(s) => s,
        // A 4 KiB head slice may bisect a trailing multi-byte UTF-8 character; measure the
        // valid prefix and reserve the conservative 2x fallback for genuine non-UTF-8 bytes.
        Err(err) if err.error_len().is_none() && err.valid_up_to() > 0 => {
            match std::str::from_utf8(&sample[..err.valid_up_to()]) {
                Ok(prefix) => prefix,
                Err(_) => return (2, 1),
            }
        }
        Err(_) => return (2, 1),
    };
    if text.is_empty() {
        return (1, 1);
    }

    let base = text.len() as u128;
    let escaped = estimated_json_content_bytes(text) as u128;
    if escaped == base {
        return (1, 1);
    }

    (escaped * ESCAPE_SAFETY_NUM, base * ESCAPE_SAFETY_DEN)
}

/// Estimate a practical per-stream page size for a compact screen of `screen_budget` bytes
/// using at most a 4 KiB sample from each channel (measured JSON escape expansion + safety
/// margin for settled valid UTF-8 streams, conservative 2x for unsettled or non-UTF-8 streams).
#[cfg(test)]
pub fn screen_page_bytes_for_budget(
    channels: &[&OutputChannel],
    settled: bool,
    metadata_bytes: usize,
    screen_budget: usize,
) -> usize {
    screen_page_bytes_for_budget_with_encoding(
        channels,
        settled,
        metadata_bytes,
        screen_budget,
        None,
    )
}

/// Same as `screen_page_bytes_for_budget`, honoring an explicit `encoding` override
/// when estimating JSON escape expansion (e.g. BOM-less UTF-16LE read via `encoding: "utf-16le"`).
pub fn screen_page_bytes_for_budget_with_encoding(
    channels: &[&OutputChannel],
    settled: bool,
    metadata_bytes: usize,
    screen_budget: usize,
    encoding_override: Option<StreamEncoding>,
) -> usize {
    let streams = channels.len().max(1);
    let body_bytes =
        body_budget_cap(screen_budget).min(screen_budget.saturating_sub(metadata_bytes));
    let per_stream_cap = (body_bytes / streams).max(1);
    let per_stream_for_ratio = |num: u128, den: u128| -> usize {
        let est = ((body_bytes as u128) * den) / (num * streams as u128);
        (est as usize).clamp(1, per_stream_cap)
    };

    if !settled {
        return per_stream_for_ratio(2, 1);
    }

    let mut max_num = 1u128;
    let mut max_den = 1u128;
    for ch in channels {
        let (num, den) = channel_expansion_ratio(ch, encoding_override);
        if num * max_den > max_num * den {
            max_num = num;
            max_den = den;
        }
    }
    per_stream_for_ratio(max_num, max_den)
}

/// Build an executable `log_read {...}` hint string prioritizing `clipped_line_start`
/// and preserving the rendering mode for filtered reads.
pub fn build_read_hint(args: &ReadHintArgs) -> String {
    args.hint((None, None))
}

impl ReadHintArgs {
    pub(crate) fn hint(&self, visible: (Option<usize>, Option<usize>)) -> String {
        format!("log_read {}", self.arguments(visible))
    }

    pub(crate) fn arguments(&self, visible: (Option<usize>, Option<usize>)) -> Value {
        let args = self;
        let mut root = Map::new();
        match &args.handle {
            ReadHintHandle::JobId(id) => {
                root.insert("job_id".to_string(), json!(id));
            }
            ReadHintHandle::LogId(id) => {
                root.insert("log_id".to_string(), json!(id));
            }
        }

        if args.include_stdout && args.include_stderr {
            root.insert("stream".to_string(), json!("both"));
        } else if args.include_stdout {
            root.insert("stream".to_string(), json!("stdout"));
        } else if args.include_stderr {
            root.insert("stream".to_string(), json!("stderr"));
        }

        if args.include_stdout {
            let offset = args
                .stdout_clipped_line_start
                .or(args.stdout_offset)
                .unwrap_or(0);
            root.insert("offset_bytes".to_string(), json!(offset));
        }
        if args.include_stderr {
            let offset = args
                .stderr_clipped_line_start
                .or(args.stderr_offset)
                .unwrap_or(0);
            root.insert("stderr_offset_bytes".to_string(), json!(offset));
        }

        let mut options = Map::new();
        if args.include_stdout
            && let Some(offset) = visible.0
        {
            options.insert("visible_offset_bytes".to_string(), json!(offset));
        }
        if args.include_stderr
            && let Some(offset) = visible.1
        {
            options.insert("stderr_visible_offset_bytes".to_string(), json!(offset));
        }
        options.insert(
            "tail_bytes".to_string(),
            json!(args.page_bytes.unwrap_or(COMPACT_SCREEN_BYTES)),
        );
        if let Some(ref pat) = args.filter_regex {
            options.insert("filter_regex".to_string(), json!(pat));
            if let Some(cs) = args.case_sensitive {
                options.insert("case_sensitive".to_string(), json!(cs));
            }
            if let Some(ctx) = args.context_lines {
                options.insert("context_lines".to_string(), json!(ctx));
            }
            if let Some(mm) = args.max_matches {
                options.insert("max_matches".to_string(), json!(mm));
            }
        }
        if args.filter_regex.is_some()
            || !args.strip_ansi
            || visible != (None, None)
            || !is_strip_ansi_default()
        {
            options.insert("strip_ansi".to_string(), json!(args.strip_ansi));
        }
        if let Some(enc) = args.encoding {
            options.insert("encoding".to_string(), json!(enc.as_str()));
        }
        root.insert("options".to_string(), Value::Object(options));

        Value::Object(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen_page_bytes_for_channels(
        channels: &[&OutputChannel],
        settled: bool,
        metadata_bytes: usize,
    ) -> usize {
        screen_page_bytes_for_budget(channels, settled, metadata_bytes, COMPACT_SCREEN_BYTES)
    }

    #[test]
    fn estimates_page_bytes_for_plain_escaped_live_and_metadata() {
        let plain = OutputChannel::new(crate::output::encoding::StreamEncoding::Auto, true);
        plain.push(b"plain ascii text");
        plain.finish();
        assert_eq!(screen_page_bytes_for_channels(&[&plain], true, 0), 3072);
        assert_eq!(
            screen_page_bytes_for_channels(&[&plain, &plain], true, 0),
            1536
        );
        assert_eq!(screen_page_bytes_for_channels(&[&plain], false, 0), 1536);
        assert_eq!(
            screen_page_bytes_for_channels(&[&plain, &plain], false, 0),
            768
        );

        let multiline = OutputChannel::new(crate::output::encoding::StreamEncoding::Auto, true);
        multiline.push(b"line1\nline2");
        multiline.finish();
        assert_eq!(screen_page_bytes_for_channels(&[&multiline], true, 0), 2607);
        assert_eq!(
            screen_page_bytes_for_channels(&[&multiline, &multiline], true, 0),
            1303
        );
        assert_eq!(
            screen_page_bytes_for_channels(&[&multiline], true, 2096),
            1697
        );
        assert_eq!(
            screen_page_bytes_for_channels(&[&multiline, &multiline], false, 5000),
            1
        );
    }

    #[test]
    fn estimates_page_bytes_from_measured_escape_density_and_utf8_boundaries() {
        // 1. Typical multi-line log (~50 B + '\n' per line): nearly double the legacy 1536 B.
        let normal_log = OutputChannel::new(crate::output::encoding::StreamEncoding::Auto, true);
        let line = "2026-12-01 INFO request completed in 12ms ok=true!\n";
        assert_eq!(line.len(), 51);
        for _ in 0..90 {
            normal_log.push(line.as_bytes());
        }
        normal_log.finish();
        let normal_page = screen_page_bytes_for_channels(&[&normal_log], true, 512);
        assert_eq!(normal_page, 2789);
        let raw_normal = normal_log.memory_head_range(0, normal_page);
        let normal_json = serde_json::to_string(std::str::from_utf8(&raw_normal).unwrap()).unwrap();
        assert!(normal_json.len() + 512 <= COMPACT_SCREEN_BYTES);

        // 2. Dense control characters ('\x00' -> \u0000, 6x expansion) tighten below 500 B.
        let ctrl = OutputChannel::new(crate::output::encoding::StreamEncoding::Auto, true);
        ctrl.push(&vec![0u8; 256]);
        ctrl.finish();
        let ctrl_page = screen_page_bytes_for_channels(&[&ctrl], true, 512);
        assert_eq!(ctrl_page, 474);
        let ctrl_text = "\0".repeat(ctrl_page);
        let ctrl_json = serde_json::to_string(&ctrl_text).unwrap();
        assert!(ctrl_json.len() + 512 <= COMPACT_SCREEN_BYTES);

        // 3. Dense JSON quotes/backslashes stay safely inside the 4 KiB budget.
        let dense_json = OutputChannel::new(crate::output::encoding::StreamEncoding::Auto, true);
        let row = "{\"path\":\"C:\\\\Users\\\\dev\\\\file.txt\",\"msg\":\"hello\\\"world\\\"\"}\n";
        for _ in 0..80 {
            dense_json.push(row.as_bytes());
        }
        dense_json.finish();
        let dense_page = screen_page_bytes_for_channels(&[&dense_json], true, 512);
        assert!(
            dense_page > 1900 && dense_page < 2600,
            "dense_page={dense_page}"
        );
        let raw_dense = dense_json.memory_head_range(0, dense_page);
        let dense_serialized =
            serde_json::to_string(std::str::from_utf8(&raw_dense).unwrap()).unwrap();
        assert!(dense_serialized.len() + 512 <= COMPACT_SCREEN_BYTES);

        // 4. >4096 B multi-line Chinese UTF-8 log whose 4096 B head slice bisects a 3-byte Hanzi.
        let cjk = OutputChannel::new(crate::output::encoding::StreamEncoding::Auto, true);
        let cjk_line = "日志记录：正常完成处理任务\n";
        assert_eq!(cjk_line.len(), 40);
        for _ in 0..120 {
            cjk.push(cjk_line.as_bytes());
        }
        cjk.finish();
        let cjk_sample = cjk.memory_head_range(0, SAMPLE_SCAN_BYTES);
        let split_err = std::str::from_utf8(&cjk_sample).unwrap_err();
        assert!(split_err.error_len().is_none());
        let cjk_page = screen_page_bytes_for_channels(&[&cjk], true, 512);
        assert!(cjk_page > 2700, "cjk_page={cjk_page}");
        let raw_cjk = cjk.memory_head_range(0, cjk_page);
        let valid_cjk = match std::str::from_utf8(&raw_cjk) {
            Ok(s) => s,
            Err(e) => std::str::from_utf8(&raw_cjk[..e.valid_up_to()]).unwrap(),
        };
        assert!(serde_json::to_string(valid_cjk).unwrap().len() + 512 <= COMPACT_SCREEN_BYTES);

        // 5. Genuine non-UTF-8 bytes (GB18030) fall back to conservative 2x expansion.
        let gb = OutputChannel::new(crate::output::encoding::StreamEncoding::Auto, true);
        gb.push(b"\xb0\xa1\xb0\xa2\xb0\xa3\n");
        gb.finish();
        assert_eq!(screen_page_bytes_for_channels(&[&gb], true, 0), 1536);

        // 6. Mixed channels take the maximum expansion ratio across streams.
        let plain = OutputChannel::new(crate::output::encoding::StreamEncoding::Auto, true);
        plain.push(b"plain ascii");
        plain.finish();
        assert_eq!(
            screen_page_bytes_for_channels(&[&plain, &ctrl], true, 0),
            237
        );
    }

    #[test]
    fn builds_read_hint_prioritizing_clipped_line_start_and_preserving_flags() {
        let hint = build_read_hint(&ReadHintArgs {
            handle: ReadHintHandle::LogId("log-42".to_string()),
            include_stdout: true,
            include_stderr: false,
            stdout_offset: Some(0),
            stderr_offset: None,
            stdout_clipped_line_start: Some(12_345),
            stderr_clipped_line_start: None,
            page_bytes: Some(1536),
            strip_ansi: false,
            filter_regex: None,
            case_sensitive: None,
            context_lines: None,
            max_matches: None,
            encoding: None,
        });
        assert_eq!(
            hint,
            r#"log_read {"log_id":"log-42","stream":"stdout","offset_bytes":12345,"options":{"tail_bytes":1536,"strip_ansi":false}}"#
        );

        let both = build_read_hint(&ReadHintArgs {
            handle: ReadHintHandle::JobId("job-7".to_string()),
            include_stdout: true,
            include_stderr: true,
            stdout_offset: Some(4096),
            stderr_offset: Some(0),
            stdout_clipped_line_start: None,
            stderr_clipped_line_start: Some(800),
            page_bytes: None,
            strip_ansi: true,
            filter_regex: None,
            case_sensitive: None,
            context_lines: None,
            max_matches: None,
            encoding: None,
        });
        assert_eq!(
            both,
            r#"log_read {"job_id":"job-7","stream":"both","offset_bytes":4096,"stderr_offset_bytes":800,"options":{"tail_bytes":4096}}"#
        );

        // Running handoff without explicit stream offsets omits stream/offset keys.
        let handoff = build_read_hint(&ReadHintArgs {
            handle: ReadHintHandle::JobId("job-9".to_string()),
            include_stdout: false,
            include_stderr: false,
            stdout_offset: None,
            stderr_offset: None,
            stdout_clipped_line_start: None,
            stderr_clipped_line_start: None,
            page_bytes: Some(512),
            strip_ansi: true,
            filter_regex: None,
            case_sensitive: None,
            context_lines: None,
            max_matches: None,
            encoding: None,
        });
        assert_eq!(
            handoff,
            r#"log_read {"job_id":"job-9","options":{"tail_bytes":512}}"#
        );
    }
    #[test]
    fn builds_read_hint_preserving_filter_regex_options() {
        let args = ReadHintArgs::for_streams(
            ReadHintHandle::JobId("job-11".to_string()),
            (true, false),
            (Some(256), None),
            (None, None),
            Some(1024),
            true,
        )
        .with_filter(Some("ERROR|FATAL"), Some(false), Some(2), Some(50));
        let hint = build_read_hint(&args);
        assert_eq!(
            hint,
            r#"log_read {"job_id":"job-11","stream":"stdout","offset_bytes":256,"options":{"tail_bytes":1024,"filter_regex":"ERROR|FATAL","case_sensitive":false,"context_lines":2,"max_matches":50,"strip_ansi":true}}"#
        );
    }

    #[test]
    fn estimates_page_bytes_accurately_for_utf16le_ascii_and_cjk() {
        let to_utf16le = |s: &str, with_bom: bool| -> Vec<u8> {
            let mut out = Vec::with_capacity(s.len() * 2 + 2);
            if with_bom {
                out.extend_from_slice(&[0xFF, 0xFE]);
            }
            for u in s.encode_utf16() {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out
        };

        // 1. Pure ASCII UTF-16LE with CRLF and BOM must NOT treat NUL high bytes as 6x `\u0000`.
        let ascii = OutputChannel::new(StreamEncoding::Utf16Le, true);
        let ascii_line = "2026-12-01 INFO cmd /u status=ok elapsed=12ms\r\n";
        ascii.push(&to_utf16le(&ascii_line.repeat(60), true));
        ascii.finish();
        let ascii_page = screen_page_bytes_for_channels(&[&ascii], true, 512);
        assert_eq!(ascii_page, 3072, "ASCII UTF-16LE should use full body cap");
        let raw_ascii = ascii.memory_head_range(0, ascii_page);
        let decoded_ascii = decode_bytes(
            &raw_ascii[..complete_utf16_end(&raw_ascii, StreamEncoding::Utf16Le)],
            StreamEncoding::Utf16Le,
            true,
        );
        assert!(serde_json::to_string(&decoded_ascii).unwrap().len() + 512 <= COMPACT_SCREEN_BYTES);

        // 2. Pure CJK UTF-16LE (2 raw bytes -> 3 UTF-8 bytes, ~1.5x * 1.08 = 1.62x) fits safely in 4 KiB.
        let cjk = OutputChannel::new(StreamEncoding::Utf16Le, true);
        let cjk_line = "中文日志输出状态正常完成任务\r\n";
        cjk.push(&to_utf16le(&cjk_line.repeat(180), false));
        cjk.finish();
        let cjk_page = screen_page_bytes_for_channels(&[&cjk], true, 512);
        assert!(
            (1700..=2100).contains(&cjk_page),
            "CJK UTF-16LE page estimate should reflect ~1.62x expansion, got {cjk_page}"
        );
        let raw_cjk = cjk.memory_head_range(0, cjk_page);
        let decoded_cjk = decode_bytes(
            &raw_cjk[..complete_utf16_end(&raw_cjk, StreamEncoding::Utf16Le)],
            StreamEncoding::Utf16Le,
            true,
        );
        assert!(serde_json::to_string(&decoded_cjk).unwrap().len() + 512 <= COMPACT_SCREEN_BYTES);

        // 3. Mixed ASCII + CJK + Emoji surrogate pairs stay accurate and within the 4 KiB screen budget.
        let mixed = OutputChannel::new(StreamEncoding::Utf16Le, true);
        let mixed_line = "task=42 状态=\"完成\" path=\"C:\\\\dev\\\\日志\" 🚀\r\n";
        mixed.push(&to_utf16le(&mixed_line.repeat(90), false));
        mixed.finish();
        let mixed_page = screen_page_bytes_for_channels(&[&mixed], true, 512);
        assert!(
            mixed_page > 2000 && mixed_page <= 3072,
            "mixed UTF-16LE page estimate unexpectedly small: {mixed_page}"
        );
        let raw_mixed = mixed.memory_head_range(0, mixed_page);
        let decoded_mixed = decode_bytes(
            &raw_mixed[..complete_utf16_end(&raw_mixed, StreamEncoding::Utf16Le)],
            StreamEncoding::Utf16Le,
            true,
        );
        assert!(serde_json::to_string(&decoded_mixed).unwrap().len() + 512 <= COMPACT_SCREEN_BYTES);
    }

    #[test]
    fn estimates_page_bytes_for_legacy_and_host_screen_budgets() {
        use agyrs_core::limits::{ANTIGRAVITY_INLINE_MAX_BYTES, DEFAULT_INLINE_MAX_BYTES};

        assert_eq!(body_budget_cap(COMPACT_SCREEN_BYTES), 3_072);
        assert_eq!(body_budget_cap(9_216), 8_192);

        let plain = OutputChannel::new(StreamEncoding::Auto, true);
        plain.push(&vec![b'a'; 16 * 1024]);
        plain.finish();

        let multiline = OutputChannel::new(StreamEncoding::Auto, true);
        let line = "2026-12-03 INFO build target=agyrs status=ok elapsed=18ms\n";
        multiline.push(line.repeat(400).as_bytes());
        multiline.finish();
        for budget in [
            9_216,
            DEFAULT_INLINE_MAX_BYTES,
            ANTIGRAVITY_INLINE_MAX_BYTES,
            16 * 1024,
        ] {
            let available = budget - 1_024;
            assert_eq!(
                screen_page_bytes_for_budget(&[&plain], true, 512, budget),
                available
            );
            assert_eq!(
                screen_page_bytes_for_budget(&[&plain, &plain], true, 512, budget),
                available / 2
            );
            assert_eq!(
                screen_page_bytes_for_budget(&[&plain], false, 512, budget),
                available / 2
            );
            let page = screen_page_bytes_for_budget(&[&multiline], true, 512, budget);
            assert!(
                (6_500..=available).contains(&page),
                "budget={budget}, page={page}"
            );
            let raw_bytes = multiline.memory_head_range(0, page);
            let raw = std::str::from_utf8(&raw_bytes).unwrap();
            assert!(serde_json::to_string(raw).unwrap().len() + 512 <= budget);
        }
    }
}
