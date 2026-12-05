//! Controlled read-only bounded UTF-8 slicing for MCP `resources`.

use super::JobRegistry;
use super::resources_tail::{read_both_streams_tail_result, read_single_stream_tail_result};
use crate::jobs::service::StreamSelection;
use crate::output::{OutputChannel, read_window};
use crate::shared::limits::{
    MAX_RESOURCE_LOG_BYTES, OUTPUT_CAP_BYTES, RESOURCE_LOG_NOTICE_RESERVE_BYTES,
};

pub(super) const NOTICE_RESERVE_BYTES: usize = RESOURCE_LOG_NOTICE_RESERVE_BYTES;
pub(super) const STDOUT_HEADER: &str = "=== stdout ===\n";
pub(super) const STDERR_HEADER: &str = "=== stderr ===\n";

/// Bounded UTF-8 log slice returned for `agyrs-shell://logs/{id}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLogReadResult {
    pub text: String,
    pub truncated: bool,
    pub next_offset: Option<u64>,
    pub total_bytes: u64,
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut idx = max_bytes.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub(super) fn ceil_char_boundary(s: &str, min_bytes: usize) -> usize {
    let mut idx = min_bytes.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

pub(super) struct FittedWindow {
    pub(super) text: String,
    pub(super) offset: u64,
    pub(super) next_offset: u64,
    pub(super) readable_bytes: u64,
    pub(super) log_truncated: bool,
}

fn fit_forward_window(
    channel: &OutputChannel,
    pos: u64,
    page_offset: u64,
    page_next_offset: u64,
    remaining: usize,
    strip_ansi: bool,
) -> Option<FittedWindow> {
    let page_span = page_next_offset.saturating_sub(page_offset) as usize;
    let mut best: Option<FittedWindow> = None;
    let mut lo = 1usize;
    let mut hi = page_span.saturating_sub(1);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let cand = read_window(channel, Some(page_offset), mid, false, strip_ansi);
        if cand.next_offset <= pos {
            lo = mid + 1;
        } else if cand.text.len() <= remaining {
            if best
                .as_ref()
                .is_none_or(|b| cand.next_offset > b.next_offset)
            {
                best = Some(FittedWindow {
                    text: cand.text,
                    offset: cand.offset,
                    next_offset: cand.next_offset,
                    readable_bytes: cand.readable_bytes,
                    log_truncated: cand.log_truncated,
                });
            }
            lo = mid + 1;
        } else {
            hi = mid.saturating_sub(1);
        }
    }
    best
}

pub(super) struct ChannelSlice {
    pub(super) text: String,
    pub(super) next_offset: u64,
    pub(super) total_bytes: u64,
    pub(super) truncated: bool,
}

fn read_channel_bounded(
    channel: &OutputChannel,
    start_offset: u64,
    max_utf8_bytes: usize,
) -> ChannelSlice {
    let strip_ansi = channel.strip_ansi();
    let total_bytes = channel.total_bytes();
    let mut readable_bytes = channel.readable_bytes();
    let mut pos = start_offset;
    let mut out = String::new();
    let mut hit_limit = false;
    let mut any_log_truncated = channel.log_truncated();

    if max_utf8_bytes == 0 {
        return ChannelSlice {
            text: out,
            next_offset: pos.min(readable_bytes),
            total_bytes,
            truncated: pos < total_bytes || any_log_truncated,
        };
    }

    while out.len() < max_utf8_bytes {
        let remaining = max_utf8_bytes - out.len();
        let chunk_cap = remaining.min(OUTPUT_CAP_BYTES);
        let page = read_window(channel, Some(pos), chunk_cap, false, strip_ansi);
        readable_bytes = page.readable_bytes;
        any_log_truncated |= page.log_truncated;

        if page.next_offset <= pos {
            break;
        }

        if page.text.len() <= remaining {
            out.push_str(&page.text);
            pos = page.next_offset;
            if pos >= readable_bytes {
                break;
            }
        } else {
            if let Some(fitted) = fit_forward_window(
                channel,
                pos,
                page.offset,
                page.next_offset,
                remaining,
                strip_ansi,
            ) {
                readable_bytes = fitted.readable_bytes;
                any_log_truncated |= fitted.log_truncated;
                out.push_str(&fitted.text);
                pos = fitted.next_offset;
            } else if out.is_empty() {
                let cut = floor_char_boundary(&page.text, remaining);
                if cut > 0 {
                    out.push_str(&page.text[..cut]);
                }
            }
            hit_limit = true;
            break;
        }
    }

    let more_bytes_remain = pos < readable_bytes || readable_bytes < total_bytes;
    ChannelSlice {
        text: out,
        next_offset: pos,
        total_bytes,
        truncated: hit_limit || more_bytes_remain || any_log_truncated,
    }
}

fn append_truncation_notice(text: &mut String, budget: usize, notice: &str) {
    if budget == 0 {
        text.clear();
        return;
    }
    if notice.len() >= budget {
        let cut = floor_char_boundary(text, budget);
        text.truncate(cut);
        return;
    }
    let max_body = budget - notice.len();
    if text.len() > max_body {
        let cut = floor_char_boundary(text, max_body);
        text.truncate(cut);
    }
    text.push_str(notice);
}

fn format_single_truncation_notice(
    stream_label: &str,
    start_offset: u64,
    slice: &ChannelSlice,
) -> String {
    if slice.next_offset == start_offset && slice.text.is_empty() {
        format!(
            "\n[truncated at byte {} of {}; increase limit or use log_read]",
            slice.next_offset, slice.total_bytes
        )
    } else {
        format!(
            "\n[truncated at byte {} of {}; continue with ?stream={stream_label}&offset={} or log_read]",
            slice.next_offset, slice.total_bytes, slice.next_offset
        )
    }
}

fn read_single_stream_result(
    channel: &OutputChannel,
    stream_label: &str,
    start_offset: u64,
    effective_limit: usize,
    append_notice_on_cap: bool,
) -> ResourceLogReadResult {
    let readable = channel.readable_bytes();
    let reserve_for_notice = append_notice_on_cap
        && (readable.saturating_sub(start_offset) > effective_limit as u64
            || channel.log_truncated());
    let body_budget = if reserve_for_notice {
        effective_limit.saturating_sub(NOTICE_RESERVE_BYTES)
    } else {
        effective_limit
    };

    let mut slice = read_channel_bounded(channel, start_offset, body_budget);
    if slice.truncated && append_notice_on_cap {
        let mut notice = format_single_truncation_notice(stream_label, start_offset, &slice);
        if !reserve_for_notice
            && effective_limit > NOTICE_RESERVE_BYTES
            && slice.text.len().saturating_add(notice.len()) > effective_limit
        {
            // UTF-8 expansion (e.g. GB18030 -> UTF-8) overflowed effective_limit despite small raw
            // byte count; re-read with notice headroom so next_offset matches the returned text end.
            let shrunk_budget = effective_limit.saturating_sub(NOTICE_RESERVE_BYTES);
            slice = read_channel_bounded(channel, start_offset, shrunk_budget);
            notice = format_single_truncation_notice(stream_label, start_offset, &slice);
        }
        append_truncation_notice(&mut slice.text, effective_limit, &notice);
    } else if slice.text.len() > effective_limit {
        let cut = floor_char_boundary(&slice.text, effective_limit);
        slice.text.truncate(cut);
        slice.truncated = true;
    }

    ResourceLogReadResult {
        text: slice.text,
        truncated: slice.truncated,
        next_offset: Some(slice.next_offset),
        total_bytes: slice.total_bytes,
    }
}

fn collect_both_streams(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    start_offset: u64,
    body_budget: usize,
) -> (String, bool, &'static str, u64) {
    let mut out = String::new();
    let mut truncated = false;
    let (next_stream, next_stream_offset) = if body_budget > STDOUT_HEADER.len() {
        out.push_str(STDOUT_HEADER);
        let stdout_budget = body_budget - out.len();
        let out_slice = read_channel_bounded(stdout, start_offset, stdout_budget);
        out.push_str(&out_slice.text);

        if out_slice.truncated {
            truncated = true;
            ("stdout", out_slice.next_offset)
        } else {
            let sep = if out.ends_with('\n') { "" } else { "\n" };
            let header_need = sep.len() + STDERR_HEADER.len();
            if out.len().saturating_add(header_need) < body_budget {
                out.push_str(sep);
                out.push_str(STDERR_HEADER);
                let stderr_budget = body_budget - out.len();
                let err_slice = read_channel_bounded(stderr, 0, stderr_budget);
                out.push_str(&err_slice.text);
                if err_slice.truncated {
                    truncated = true;
                }
                ("stderr", err_slice.next_offset)
            } else {
                truncated = true;
                ("stderr", 0)
            }
        }
    } else {
        let out_slice = read_channel_bounded(stdout, start_offset, body_budget);
        out.push_str(&out_slice.text);
        truncated = true;
        ("stdout", out_slice.next_offset)
    };
    (out, truncated, next_stream, next_stream_offset)
}

fn read_both_streams_result(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    merged: bool,
    start_offset: u64,
    effective_limit: usize,
    append_notice_on_cap: bool,
) -> ResourceLogReadResult {
    let stdout_total = stdout.total_bytes();
    let stderr_total = stderr.total_bytes();

    if merged || stderr_total == 0 {
        return read_single_stream_result(
            stdout,
            "stdout",
            start_offset,
            effective_limit,
            append_notice_on_cap,
        );
    }

    if stdout_total == 0 {
        let has_header_room = effective_limit > STDERR_HEADER.len();
        let inner_limit = if has_header_room {
            effective_limit - STDERR_HEADER.len()
        } else {
            effective_limit
        };
        let mut res = read_single_stream_result(
            stderr,
            "stderr",
            start_offset,
            inner_limit,
            append_notice_on_cap,
        );
        if !res.text.is_empty() && has_header_room {
            res.text.insert_str(0, STDERR_HEADER);
        }
        return res;
    }

    let combined_total = stdout_total.saturating_add(stderr_total);
    let stdout_readable = stdout.readable_bytes();
    let stderr_readable = stderr.readable_bytes();

    // If caller seeks past stdout into stderr, slice stderr directly.
    if start_offset >= stdout_readable {
        let stderr_off = start_offset.saturating_sub(stdout_readable);
        let mut res = read_single_stream_result(
            stderr,
            "stderr",
            stderr_off,
            effective_limit,
            append_notice_on_cap,
        );
        res.total_bytes = combined_total;
        res.next_offset = res.next_offset.map(|n| stdout_readable.saturating_add(n));
        return res;
    }

    let estimated_remaining = stdout_readable
        .saturating_sub(start_offset)
        .saturating_add(stderr_readable)
        .saturating_add((STDOUT_HEADER.len() + STDERR_HEADER.len() + 1) as u64);
    let reserve = if append_notice_on_cap
        && (estimated_remaining > effective_limit as u64
            || stdout.log_truncated()
            || stderr.log_truncated())
    {
        NOTICE_RESERVE_BYTES
    } else {
        0
    };
    let body_budget = effective_limit.saturating_sub(reserve);

    let (mut out, mut truncated, mut next_stream, mut next_stream_offset) =
        collect_both_streams(stdout, stderr, start_offset, body_budget);

    if truncated && append_notice_on_cap {
        let mut notice = format!(
            "\n[truncated; continue with ?stream={next_stream}&offset={next_stream_offset} or log_read]"
        );
        if reserve == 0
            && effective_limit > NOTICE_RESERVE_BYTES
            && out.len().saturating_add(notice.len()) > effective_limit
        {
            let shrunk_budget = effective_limit.saturating_sub(NOTICE_RESERVE_BYTES);
            (out, truncated, next_stream, next_stream_offset) =
                collect_both_streams(stdout, stderr, start_offset, shrunk_budget);
            notice = format!(
                "\n[truncated; continue with ?stream={next_stream}&offset={next_stream_offset} or log_read]"
            );
        }
        append_truncation_notice(&mut out, effective_limit, &notice);
    } else if out.len() > effective_limit {
        let cut = floor_char_boundary(&out, effective_limit);
        out.truncate(cut);
        truncated = true;
    }

    let next_combined = if next_stream == "stderr" {
        stdout_readable.saturating_add(next_stream_offset)
    } else {
        next_stream_offset
    };

    ResourceLogReadResult {
        text: out,
        truncated,
        next_offset: Some(next_combined),
        total_bytes: combined_total,
    }
}

struct StreamReadSpec {
    stream: StreamSelection,
    start_offset: u64,
    effective_limit: usize,
    from_tail: bool,
    append_notice_on_cap: bool,
}

pub(super) fn read_resource_log(
    registry: &JobRegistry,
    id: &str,
    stream: StreamSelection,
    offset: usize,
    limit: usize,
) -> Option<ResourceLogReadResult> {
    read_resource_log_with_notice(
        registry,
        id,
        stream,
        offset,
        limit,
        limit >= MAX_RESOURCE_LOG_BYTES,
    )
}

pub(super) fn read_resource_log_with_notice(
    registry: &JobRegistry,
    id: &str,
    stream: StreamSelection,
    offset: usize,
    limit: usize,
    append_notice_on_cap: bool,
) -> Option<ResourceLogReadResult> {
    read_resource_log_inner(
        registry,
        id,
        stream,
        offset,
        limit,
        false,
        append_notice_on_cap,
    )
}

pub(super) fn read_resource_log_tail(
    registry: &JobRegistry,
    id: &str,
    stream: StreamSelection,
    limit: usize,
    append_notice_on_cap: bool,
) -> Option<ResourceLogReadResult> {
    read_resource_log_inner(registry, id, stream, 0, limit, true, append_notice_on_cap)
}

fn read_resource_log_inner(
    registry: &JobRegistry,
    id: &str,
    stream: StreamSelection,
    offset: usize,
    limit: usize,
    from_tail: bool,
    append_notice_on_cap: bool,
) -> Option<ResourceLogReadResult> {
    let spec = StreamReadSpec {
        stream,
        start_offset: offset as u64,
        effective_limit: limit.clamp(1, MAX_RESOURCE_LOG_BYTES),
        from_tail,
        append_notice_on_cap: append_notice_on_cap || limit >= MAX_RESOURCE_LOG_BYTES,
    };

    if let Some(job) = registry.get_job(id) {
        return Some(dispatch_stream_read(
            job.handle.stdout(),
            job.handle.stderr(),
            job.handle.merge_stderr(),
            &spec,
        ));
    }

    if let Some(log) = registry.get_log(id) {
        return Some(dispatch_stream_read(
            &log.stdout,
            &log.stderr,
            log.merge_stderr,
            &spec,
        ));
    }

    None
}

fn dispatch_stream_read(
    stdout: &OutputChannel,
    stderr: &OutputChannel,
    merged: bool,
    spec: &StreamReadSpec,
) -> ResourceLogReadResult {
    match spec.stream {
        StreamSelection::Stdout => {
            if spec.from_tail {
                read_single_stream_tail_result(
                    stdout,
                    "stdout",
                    spec.effective_limit,
                    spec.append_notice_on_cap,
                )
            } else {
                read_single_stream_result(
                    stdout,
                    "stdout",
                    spec.start_offset,
                    spec.effective_limit,
                    spec.append_notice_on_cap,
                )
            }
        }
        StreamSelection::Stderr => {
            if merged {
                let notice = "Stderr was merged into stdout for this handle; read ?stream=stdout or ?stream=both instead.";
                let text = if spec.effective_limit < notice.len() {
                    let cut = floor_char_boundary(notice, spec.effective_limit);
                    notice[..cut].to_string()
                } else {
                    notice.to_string()
                };
                ResourceLogReadResult {
                    text,
                    truncated: false,
                    next_offset: None,
                    total_bytes: stdout.total_bytes(),
                }
            } else if spec.from_tail {
                read_single_stream_tail_result(
                    stderr,
                    "stderr",
                    spec.effective_limit,
                    spec.append_notice_on_cap,
                )
            } else {
                read_single_stream_result(
                    stderr,
                    "stderr",
                    spec.start_offset,
                    spec.effective_limit,
                    spec.append_notice_on_cap,
                )
            }
        }
        StreamSelection::Both => {
            if spec.from_tail {
                read_both_streams_tail_result(
                    stdout,
                    stderr,
                    merged,
                    spec.effective_limit,
                    spec.append_notice_on_cap,
                )
            } else {
                read_both_streams_result(
                    stdout,
                    stderr,
                    merged,
                    spec.start_offset,
                    spec.effective_limit,
                    spec.append_notice_on_cap,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Runtime;
    use crate::jobs::registry::{AuditTarget, RegistryLimits, RetainedLogRegistration};
    use crate::output::{ChannelConfig, StreamEncoding};

    fn test_registry() -> JobRegistry {
        JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        })
    }

    #[test]
    fn reads_retained_logs_with_stream_offset_limit_and_1mib_cap() {
        let reg = test_registry();

        let out_ch = OutputChannel::new(StreamEncoding::Auto, true);
        out_ch.push(b"0123456789abcdef");
        out_ch.finish();
        let err_ch = OutputChannel::new(StreamEncoding::Auto, true);
        err_ch.push(b"ERR-BODY");
        err_ch.finish();

        let log = reg.register_log(RetainedLogRegistration {
            audit_id: Some("aud-res-1".to_string()),
            runtime: Runtime::Bash,
            cwd: r"D:\agyrs".to_string(),
            merge_stderr: false,
            stdout: out_ch,
            stderr: err_ch,
            exit_code: 0,
            failed: false,
            timed_out: false,
            killed_by: None,
        });

        // Stream slicing + paging.
        let p1 = reg
            .read_resource_log(&log.log_id, StreamSelection::Stdout, 0, 10)
            .unwrap();
        assert_eq!(p1.text, "0123456789");
        assert!(p1.truncated);
        assert_eq!(p1.next_offset, Some(10));

        let p2 = reg
            .read_resource_log(&log.log_id, StreamSelection::Stdout, 10, 10)
            .unwrap();
        assert_eq!(p2.text, "abcdef");
        assert!(!p2.truncated);

        let err_only = reg
            .read_resource_log(&log.log_id, StreamSelection::Stderr, 0, 100)
            .unwrap();
        assert_eq!(err_only.text, "ERR-BODY");
        assert!(!err_only.truncated);

        let both = reg
            .read_resource_log(&log.log_id, StreamSelection::Both, 0, 1024)
            .unwrap();
        assert!(both.text.contains("=== stdout ===\n0123456789abcdef"));
        assert!(both.text.contains("=== stderr ===\nERR-BODY"));
        assert!(!both.truncated);

        // Unknown handle returns None.
        assert!(
            reg.read_resource_log("no-such-id", StreamSelection::Both, 0, 1024)
                .is_none()
        );

        // > 1 MiB stream truncates cleanly at <= 1 MiB with continuation notice.
        let big_ch = OutputChannel::with_config(ChannelConfig {
            encoding: StreamEncoding::Auto,
            strip_ansi: true,
            memory_cap: MAX_RESOURCE_LOG_BYTES + 200_000,
            spill_cap: 0,
            ..ChannelConfig::default()
        });
        let chunk = vec![b'A'; 64 * 1024];
        for _ in 0..18 {
            big_ch.push(&chunk);
        }
        big_ch.finish();
        let big_log = reg.register_log(RetainedLogRegistration {
            audit_id: None,
            runtime: Runtime::Bash,
            cwd: r"D:\agyrs".to_string(),
            merge_stderr: true,
            stdout: big_ch,
            stderr: OutputChannel::new(StreamEncoding::Auto, true),
            exit_code: 0,
            failed: false,
            timed_out: false,
            killed_by: None,
        });

        let capped = reg
            .read_resource_log(
                &big_log.log_id,
                StreamSelection::Both,
                0,
                MAX_RESOURCE_LOG_BYTES,
            )
            .unwrap();
        assert!(capped.truncated);
        assert!(capped.text.len() <= MAX_RESOURCE_LOG_BYTES);
        assert!(capped.text.contains("truncated"));
        assert!(capped.text.contains("log_read"));
    }

    #[test]
    fn utf8_expansion_truncation_notice_keeps_next_offset_lossless() {
        let reg = test_registry();
        // 300 GB18030 CJK chars = 600 raw bytes, decoding to 900 UTF-8 bytes (> 800 B limit).
        let text = "中".repeat(300);
        let (encoded, _, _) = encoding_rs::GB18030.encode(&text);
        assert_eq!(encoded.len(), 600);
        let out_ch = OutputChannel::new(StreamEncoding::Gb18030, true);
        out_ch.push(&encoded);
        out_ch.finish();
        let log = reg.register_log(RetainedLogRegistration {
            audit_id: None,
            runtime: Runtime::Bash,
            cwd: r"D:\agyrs".to_string(),
            merge_stderr: true,
            stdout: out_ch,
            stderr: OutputChannel::new(StreamEncoding::Auto, true),
            exit_code: 0,
            failed: false,
            timed_out: false,
            killed_by: None,
        });

        let p1 = reg
            .read_resource_log_with_notice(&log.log_id, StreamSelection::Stdout, 0, 800, true)
            .unwrap();
        assert!(p1.truncated);
        assert!(p1.text.len() <= 800);
        assert!(p1.text.contains("truncated"));
        let body1 = p1.text.split("\n[truncated").next().unwrap();
        let next = p1.next_offset.unwrap() as usize;
        let p2 = reg
            .read_resource_log_with_notice(&log.log_id, StreamSelection::Stdout, next, 800, true)
            .unwrap();
        assert!(!p2.truncated, "second page should finish cleanly: {p2:?}");
        assert_eq!(format!("{body1}{}", p2.text), text);
    }

    fn reconstruct_all_pages(
        reg: &JobRegistry,
        log_id: &str,
        page_limit: usize,
        append_notice: bool,
    ) -> String {
        let mut offset = 0usize;
        let mut out = String::new();
        for step in 0..128 {
            let page = reg
                .read_resource_log_with_notice(
                    log_id,
                    StreamSelection::Stdout,
                    offset,
                    page_limit,
                    append_notice,
                )
                .unwrap();
            assert!(
                page.text.len() <= page_limit,
                "step={step} exceeded limit {page_limit}: len={}",
                page.text.len()
            );
            let body = if append_notice && page.truncated {
                page.text.split("\n[truncated").next().unwrap()
            } else {
                page.text.as_str()
            };
            out.push_str(body);
            if !page.truncated {
                return out;
            }
            let next = page.next_offset.unwrap() as usize;
            assert!(
                next > offset,
                "step={step} failed to advance past offset={offset}: {page:?}"
            );
            offset = next;
        }
        panic!("paging did not finish within 128 steps");
    }

    #[test]
    fn binary_search_resource_paging_reconstructs_mixed_gb18030_utf16le_and_ansi_losslessly() {
        let reg = test_registry();

        // 1. GB18030 CJK-then-ASCII and ASCII-then-CJK (non-uniform UTF-8 expansion).
        let cjk_then_ascii = format!(
            "{}{}",
            "中文日志".repeat(45),
            "ascii-tail-0123456789\n".repeat(15)
        );
        let ascii_then_cjk = format!(
            "{}{}",
            "ascii-head-0123456789\n".repeat(15),
            "中文日志".repeat(45)
        );
        for (label, expected) in [
            ("cjk_then_ascii", cjk_then_ascii),
            ("ascii_then_cjk", ascii_then_cjk),
        ] {
            let (encoded, _, _) = encoding_rs::GB18030.encode(&expected);
            let ch = OutputChannel::new(StreamEncoding::Gb18030, true);
            ch.push(&encoded);
            ch.finish();
            let log = reg.register_log(RetainedLogRegistration {
                audit_id: None,
                runtime: Runtime::Bash,
                cwd: r"D:\agyrs".to_string(),
                merge_stderr: true,
                stdout: ch,
                stderr: OutputChannel::new(StreamEncoding::Auto, true),
                exit_code: 0,
                failed: false,
                timed_out: false,
                killed_by: None,
            });
            assert_eq!(
                reconstruct_all_pages(&reg, &log.log_id, 97, false),
                expected,
                "GB18030 raw paging drifted for {label}"
            );
            assert_eq!(
                reconstruct_all_pages(&reg, &log.log_id, 300, true),
                expected,
                "GB18030 notice paging drifted for {label}"
            );
        }

        // 2. UTF-16LE mixed CJK + ASCII (odd-offset & expansion hazard for linear interpolation).
        let utf16_expected = format!(
            "{}{}{}",
            "标题：构建开始\n".repeat(25),
            "step=compile ok=true\n".repeat(25),
            "完成状态🚀\n".repeat(25)
        );
        let raw_utf16: Vec<u8> = utf16_expected
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let ch_utf16 = OutputChannel::new(StreamEncoding::Utf16Le, true);
        ch_utf16.push(&raw_utf16);
        ch_utf16.finish();
        let log_utf16 = reg.register_log(RetainedLogRegistration {
            audit_id: None,
            runtime: Runtime::Pwsh,
            cwd: r"D:\agyrs".to_string(),
            merge_stderr: true,
            stdout: ch_utf16,
            stderr: OutputChannel::new(StreamEncoding::Auto, true),
            exit_code: 0,
            failed: false,
            timed_out: false,
            killed_by: None,
        });
        assert_eq!(
            reconstruct_all_pages(&reg, &log_utf16.log_id, 83, false),
            utf16_expected
        );
        assert_eq!(
            reconstruct_all_pages(&reg, &log_utf16.log_id, 320, true),
            utf16_expected
        );

        // 3. ANSI color escape sequences stripped across tight page boundaries.
        let mut raw_ansi = String::new();
        let mut expected_ansi = String::new();
        for i in 0..40 {
            raw_ansi.push_str(&format!("\x1b[31mERR-{i:02}\x1b[0m \x1b[32m测试\x1b[0m\n"));
            expected_ansi.push_str(&format!("ERR-{i:02} 测试\n"));
        }
        let ch_ansi = OutputChannel::new(StreamEncoding::Auto, true);
        ch_ansi.push(raw_ansi.as_bytes());
        ch_ansi.finish();
        let log_ansi = reg.register_log(RetainedLogRegistration {
            audit_id: None,
            runtime: Runtime::Bash,
            cwd: r"D:\agyrs".to_string(),
            merge_stderr: true,
            stdout: ch_ansi,
            stderr: OutputChannel::new(StreamEncoding::Auto, true),
            exit_code: 0,
            failed: false,
            timed_out: false,
            killed_by: None,
        });
        assert_eq!(
            reconstruct_all_pages(&reg, &log_ansi.log_id, 29, false),
            expected_ansi
        );
    }

    #[test]
    fn resource_tail_reads_bounded_single_dual_and_multibyte_streams() {
        let reg = test_registry();
        let out_ch = OutputChannel::new(StreamEncoding::Auto, true);
        out_ch.push(format!("{}TAIL_OUT_END\n", "A".repeat(2_000)).as_bytes());
        out_ch.finish();
        let err_ch = OutputChannel::new(StreamEncoding::Auto, true);
        err_ch.push(format!("{}TAIL_ERR_END\n", "E".repeat(2_000)).as_bytes());
        err_ch.finish();
        let log = reg.register_log(RetainedLogRegistration {
            audit_id: None,
            runtime: Runtime::Bash,
            cwd: r"D:\agyrs".to_string(),
            merge_stderr: false,
            stdout: out_ch,
            stderr: err_ch,
            exit_code: 1,
            failed: true,
            timed_out: false,
            killed_by: None,
        });

        let small_tail = reg
            .read_resource_log_tail(&log.log_id, StreamSelection::Stdout, 64, false)
            .unwrap();
        assert!(small_tail.truncated);
        assert_eq!(small_tail.text.len(), 64);
        assert!(small_tail.text.ends_with("TAIL_OUT_END\n"));

        let noticed_tail = reg
            .read_resource_log_tail(&log.log_id, StreamSelection::Stdout, 512, true)
            .unwrap();
        assert!(noticed_tail.truncated);
        assert!(noticed_tail.text.len() <= 512);
        assert!(noticed_tail.text.contains("TAIL_OUT_END\n"));
        assert!(noticed_tail.text.contains("truncated tail"));

        let both_tail = reg
            .read_resource_log_tail(&log.log_id, StreamSelection::Both, 512, true)
            .unwrap();
        assert!(both_tail.truncated);
        assert!(both_tail.text.len() <= 512);
        assert!(both_tail.text.contains("=== stdout ===\n"));
        assert!(both_tail.text.contains("TAIL_OUT_END\n"));
        assert!(both_tail.text.contains("=== stderr ===\n"));
        assert!(both_tail.text.contains("TAIL_ERR_END\n"));
        assert!(both_tail.text.contains("truncated tail"));

        // GB18030 tail respects UTF-8 byte budget without splitting characters.
        let gb_text = format!("{}尾部标记", "汉".repeat(200));
        let (gb_raw, _, _) = encoding_rs::GB18030.encode(&gb_text);
        let gb_ch = OutputChannel::new(StreamEncoding::Gb18030, true);
        gb_ch.push(&gb_raw);
        gb_ch.finish();
        let gb_log = reg.register_log(RetainedLogRegistration {
            audit_id: None,
            runtime: Runtime::Bash,
            cwd: r"D:\agyrs".to_string(),
            merge_stderr: true,
            stdout: gb_ch,
            stderr: OutputChannel::new(StreamEncoding::Auto, true),
            exit_code: 0,
            failed: false,
            timed_out: false,
            killed_by: None,
        });
        let gb_tail = reg
            .read_resource_log_tail(&gb_log.log_id, StreamSelection::Stdout, 64, false)
            .unwrap();
        assert!(gb_tail.truncated);
        assert!(gb_tail.text.len() <= 64);
        assert!(gb_tail.text.ends_with("尾部标记"));

        // UTF-16LE tail with 32 KiB < limit <= 64 KiB must use chunked path instead of capping at 32 KiB.
        let utf16_body = format!("{}UTF16_TAIL_END", "A".repeat(49_986));
        let utf16_raw: Vec<u8> = utf16_body
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let u16_ch = OutputChannel::new(StreamEncoding::Utf16Le, true);
        u16_ch.push(&utf16_raw);
        u16_ch.finish();
        let u16_log = reg.register_log(RetainedLogRegistration {
            audit_id: None,
            runtime: Runtime::Pwsh,
            cwd: r"D:\agyrs".to_string(),
            merge_stderr: true,
            stdout: u16_ch,
            stderr: OutputChannel::new(StreamEncoding::Auto, true),
            exit_code: 0,
            failed: false,
            timed_out: false,
            killed_by: None,
        });
        let u16_tail = reg
            .read_resource_log_tail(&u16_log.log_id, StreamSelection::Stdout, 45_000, false)
            .unwrap();
        assert!(u16_tail.truncated);
        assert_eq!(u16_tail.text.len(), 45_000);
        assert!(u16_tail.text.ends_with("UTF16_TAIL_END"));
    }
}
