//! Selected page rendering and compact default-snapshot screen fitting for `log_read` / `job_wait`.

use crate::jobs::read::{PreparedRead, ReadBody, ReadJobRequest, ReadResume};
use crate::jobs::service::{
    PayloadRenderOptions, ReadOptions, ReadTarget, SelectedPages, SelectedStreamPage,
    StreamSelection, build_target_payload, suggested_log_page_bytes_with_encoding,
};
use crate::output::{
    LineSelectParams, OutputChannel, ReadHintArgs, ReadHintHandle, TailSelectionSnapshot,
    select_log_lines_from, select_log_lines_with_snapshot,
};
use crate::shared::present::{
    FIT_SEARCH_TOLERANCE, ShellWireBudget, binary_search_budget, compact_wire_len,
};
use crate::shared::settings::configured_preview_bytes;
use regex::Regex;
use serde_json::{Map, Value, json};

const DEFAULT_MAX_MATCHES: usize = 100;

impl ReadHintArgs {
    fn with_read_options(self, options: &ReadOptions) -> Self {
        self.with_encoding(options.encoding).with_filter(
            options.filter_regex.as_deref(),
            options.case_sensitive,
            options.context_lines,
            options.max_matches,
        )
    }
}

pub(super) fn continuation(req: &ReadJobRequest, target: &ReadTarget, body: &ReadBody) -> Value {
    let payload = &body.payload;
    let Some(handle) = target.read_hint_handle() else {
        return agyrs_core::continuation::end(false);
    };
    let running = payload["still_running"] == true || payload["status"] == "running";
    // Omitted offsets on wait_for_output are captured before waiting. Only
    // an actual tail preview needs to offer a replay from zero.
    let tail = !req.is_paging() && !is_forward_default_filter(req, false);
    let opts = &body.render_opts;
    let mut remaining = 0_u64;
    let mut offset = |stream: &str, next_key: &str| {
        if !req.stream.unwrap_or_default().includes_name(stream)
            || (stream == "stderr" && target.merge_stderr())
        {
            return None;
        }
        let readable = payload[format!("{stream}_readable_bytes")]
            .as_u64()
            .unwrap_or_default();
        let mut next = payload[next_key].as_u64().unwrap_or_default();
        let start = payload[format!("{stream}_offset")]
            .as_u64()
            .unwrap_or_default();
        let (resume, requested) = if stream == "stdout" {
            (body.resume.stdout, opts.offset_bytes)
        } else {
            (body.resume.stderr, opts.stderr_offset_bytes)
        };
        if let Some(original) = resume {
            next = original;
        } else if body.resume.page_bytes.is_some() {
            return None;
        } else if requested.is_none()
            && start > 0
            && (req.options.filter_regex.is_none()
                || tail && payload["selection_truncated"][stream] == true)
        {
            next = 0;
        }
        remaining = remaining.saturating_add(readable.saturating_sub(next));
        (next < readable || running).then_some(next)
    };
    let stdout = offset("stdout", "next_offset");
    let stderr = offset("stderr", "next_stderr_offset");
    if stdout.is_none() && stderr.is_none() {
        return agyrs_core::continuation::end(
            payload["log_truncated"] != true
                && !payload["selection_truncated"]
                    .as_object()
                    .is_some_and(|streams| streams.values().any(|flag| flag == true)),
        );
    }
    let options = &req.options;
    // The preview includes a redundant hint. Forward pages have their own budget.
    let fitted_tail = opts
        .tail_bytes
        .filter(|&bytes| {
            tail && bytes < options.tail_bytes.unwrap_or_else(configured_preview_bytes)
        })
        .map(|bytes| body.replay_page_bytes.unwrap_or(bytes));
    let page_bytes = body.resume.page_bytes.or(fitted_tail).or_else(|| {
        options
            .tail_bytes
            .filter(|_| !body.resume.has_offset_override())
    });
    let mut arguments = ReadHintArgs::for_streams(
        handle,
        (stdout.is_some(), stderr.is_some()),
        (stdout, stderr),
        (None, None),
        page_bytes,
        opts.strip_ansi,
    )
    .with_read_options(options)
    .arguments(body.resume.visible_offsets);
    if page_bytes.is_none()
        && let Some(map) = arguments["options"].as_object_mut()
    {
        map.shift_remove("tail_bytes");
    }
    agyrs_core::continuation::page("log_read", arguments, remaining)
}

struct StreamFitSnapshot {
    snapshot: TailSelectionSnapshot,
    bytes_total: u64,
    readable_bytes: u64,
    log_truncated: bool,
    has_filter: bool,
}

impl StreamFitSnapshot {
    fn render(&self, tail_bytes: usize) -> SelectedStreamPage {
        let res = self.snapshot.render_for_tail_bytes(tail_bytes);
        SelectedStreamPage {
            clipped_line_start: self.snapshot.replay_start(&res),
            text: res.text,
            offset: res.offset,
            next_offset: res.next_offset,
            next_visible_offset: res.next_visible_offset,
            bytes_total: self.bytes_total,
            readable_bytes: self.readable_bytes,
            log_truncated: self.log_truncated || res.spill_error.is_some(),
            error: res.spill_error,
            match_count: self.has_filter.then_some(res.match_count),
            selection_truncated: res.selection_truncated,
            long_lines_skipped: res.long_lines_skipped,
        }
    }
}

/// Captured per-stream tail lines from the initial `select_pages` scan so `fit_default_snapshot_in_place`
/// can shrink `tail_bytes` in memory without re-scanning full spilled logs on each bisection step.
pub(crate) struct SelectedPagesSnapshot {
    stdout: Option<StreamFitSnapshot>,
    stderr: Option<StreamFitSnapshot>,
}

impl SelectedPagesSnapshot {
    pub(super) fn render(&self, tail_bytes: usize) -> SelectedPages {
        SelectedPages {
            stdout: self.stdout.as_ref().map(|s| s.render(tail_bytes)),
            stderr: self.stderr.as_ref().map(|s| s.render(tail_bytes)),
        }
    }
}

pub(crate) fn select_pages_with_snapshot(
    target: &ReadTarget,
    req: &ReadJobRequest,
    filter_pattern: Option<&Regex>,
    offsets: (Option<u64>, Option<u64>),
    tail_bytes: Option<usize>,
    strip_ansi: bool,
    capture_snapshot: bool,
) -> (Option<SelectedPages>, Option<SelectedPagesSnapshot>) {
    let (offset_bytes, stderr_offset_bytes) = offsets;
    if req.options.filter_regex.is_none() && req.options.tail_lines.is_none() {
        return (None, None);
    }
    let Some((stdout_ch, stderr_ch)) = target.channels() else {
        return (None, None);
    };
    let sel = req.stream.unwrap_or(StreamSelection::Both);
    let mut pages = SelectedPages::default();
    let mut snap = SelectedPagesSnapshot {
        stdout: None,
        stderr: None,
    };

    let run_one = |ch: &OutputChannel,
                   offset: Option<u64>,
                   visible: Option<usize>|
     -> (SelectedStreamPage, Option<StreamFitSnapshot>) {
        let params = LineSelectParams {
            filter_regex: filter_pattern.cloned(),
            tail_lines: req.options.tail_lines,
            tail_bytes,
            context_lines: req.options.context_lines.unwrap_or(0),
            max_matches: req.options.max_matches.unwrap_or(DEFAULT_MAX_MATCHES),
            offset,
            strip_ansi,
            encoding: req.options.encoding,
        };
        let (res, tail_snap) = if capture_snapshot {
            select_log_lines_with_snapshot(ch, &params)
        } else {
            (
                select_log_lines_from(ch, &params, visible.unwrap_or_default()),
                None,
            )
        };
        let readable = ch.readable_bytes();
        let bytes_total = ch.total_bytes();
        let base_log_truncated = ch.log_truncated();
        let page = SelectedStreamPage {
            clipped_line_start: tail_snap
                .as_ref()
                .map_or(res.clipped_line_start, |snap| snap.replay_start(&res)),
            text: res.text,
            offset: res.offset,
            next_offset: res.next_offset,
            next_visible_offset: res.next_visible_offset,
            bytes_total,
            readable_bytes: readable,
            log_truncated: base_log_truncated || res.spill_error.is_some(),
            error: res.spill_error,
            match_count: filter_pattern.map(|_| res.match_count),
            selection_truncated: res.selection_truncated,
            long_lines_skipped: res.long_lines_skipped,
        };
        let fit_snap = tail_snap.map(|snapshot| StreamFitSnapshot {
            snapshot,
            bytes_total,
            readable_bytes: readable,
            log_truncated: base_log_truncated,
            has_filter: filter_pattern.is_some(),
        });
        (page, fit_snap)
    };

    if sel.includes_stdout() {
        let (page, s) = run_one(stdout_ch, offset_bytes, req.options.visible_offset_bytes);
        pages.stdout = Some(page);
        snap.stdout = s;
    }
    if sel.includes_stderr() {
        let (page, s) = run_one(
            stderr_ch,
            stderr_offset_bytes,
            req.options.stderr_visible_offset_bytes,
        );
        pages.stderr = Some(page);
        snap.stderr = s;
    }
    let out_snap = (snap.stdout.is_some() || snap.stderr.is_some()).then_some(snap);
    (Some(pages), out_snap)
}

struct SnapshotFitCtx<'a> {
    target: &'a ReadTarget,
    req: &'a ReadJobRequest,
    prepared: &'a PreparedRead,
    render_opts: &'a PayloadRenderOptions,
    observation: &'a Map<String, Value>,
    pages_snapshot: Option<&'a SelectedPagesSnapshot>,
    handle: &'a ReadHintHandle,
    streams: &'a [&'static str],
    effective_page: usize,
    screen_budget: usize,
    forward_filter: bool,
    wire_budget: Option<ShellWireBudget>,
}

fn is_forward_default_filter(req: &ReadJobRequest, diagnostic_tail: bool) -> bool {
    !diagnostic_tail
        && !req.is_paging()
        && req.options.filter_regex.is_some()
        && req.options.tail_lines.is_none()
        && req.options.tail_bytes.is_none()
}

fn forward_filter_next_offset(map: &Map<String, Value>, stream: &str) -> Option<u64> {
    let (next_key, readable_key) = if stream == "stdout" {
        ("next_offset", "stdout_readable_bytes")
    } else {
        ("next_stderr_offset", "stderr_readable_bytes")
    };
    let next_off = map.get(next_key).and_then(Value::as_u64)?;
    let readable = map.get(readable_key).and_then(Value::as_u64).unwrap_or(0);
    let sel_trunc = map
        .get("selection_truncated")
        .is_some_and(|flags| flags[stream] == true);
    let running = map.get("still_running") == Some(&Value::Bool(true))
        || map.get("status").and_then(Value::as_str) == Some("running");
    (running || (next_off < readable && (sel_trunc || next_off > 0))).then_some(next_off)
}

struct TruncatedFilterHint {
    streams: Vec<&'static str>,
    stdout_offset: Option<u64>,
    stderr_offset: Option<u64>,
}

fn detect_truncated_filter_hint(
    result: &Value,
    clipped_stdout: Option<u64>,
    clipped_stderr: Option<u64>,
) -> Option<TruncatedFilterHint> {
    let map = result.as_object()?;
    let sel_trunc = map.get("selection_truncated")?.as_object()?;
    let mut streams = Vec::with_capacity(2);
    let mut stdout_offset = None;
    let mut stderr_offset = None;
    for (stream, next_key, readable_key, clipped) in [
        (
            "stdout",
            "next_offset",
            "stdout_readable_bytes",
            clipped_stdout,
        ),
        (
            "stderr",
            "next_stderr_offset",
            "stderr_readable_bytes",
            clipped_stderr,
        ),
    ] {
        let next_off = map.get(next_key).and_then(Value::as_u64);
        let readable = map.get(readable_key).and_then(Value::as_u64).unwrap_or(0);
        let has_more = sel_trunc.get(stream).and_then(Value::as_bool) == Some(true)
            && next_off.is_some_and(|off| off < readable);
        if has_more {
            streams.push(stream);
            if stream == "stdout" {
                stdout_offset = next_off;
            } else {
                stderr_offset = next_off;
            }
        } else if clipped.is_some() {
            streams.push(stream);
        }
    }
    (stdout_offset.is_some() || stderr_offset.is_some()).then_some(TruncatedFilterHint {
        streams,
        stdout_offset,
        stderr_offset,
    })
}

pub(super) fn attach_job_read_hint(
    target: &ReadTarget,
    req: &ReadJobRequest,
    prepared: &PreparedRead,
    body: &mut ReadBody,
    compact_screen_budget: Option<usize>,
    wire_budget: Option<ShellWireBudget>,
) {
    let clipped = &body.resume;
    let result = &mut body.payload;
    let Some(handle) = target.read_hint_handle() else {
        return;
    };
    let strip_ansi = body.render_opts.strip_ansi;
    let emit_hint = |result: &mut Value, streams, offsets, page_bytes, visible_offsets| {
        let hint = ReadHintArgs::for_streams(
            handle.clone(),
            streams,
            offsets,
            (clipped.stdout, clipped.stderr),
            page_bytes,
            strip_ansi,
        )
        .with_read_options(&req.options)
        .hint(visible_offsets);
        if let Some(obj) = result.as_object_mut() {
            obj.insert("read_hint".to_string(), json!(hint));
        }
    };

    let mut cached_page_bytes: Option<(Vec<&'static str>, usize)> = None;
    let mut page_size = |streams: &[&'static str], budget| {
        if let Some((ref cached_streams, cached)) = cached_page_bytes
            && cached_streams == streams
        {
            return cached;
        }
        let size =
            suggested_log_page_bytes_with_encoding(target, streams, budget, req.options.encoding);
        cached_page_bytes = Some((streams.to_vec(), size));
        size
    };
    if clipped.has_offset_override() {
        let mut clipped_streams = Vec::new();
        if clipped.stdout.is_some() {
            clipped_streams.push("stdout");
        }
        if clipped.stderr.is_some() {
            clipped_streams.push("stderr");
        }
        let page_bytes = compact_screen_budget.map(|budget| page_size(&clipped_streams, budget));
        emit_hint(
            result,
            (clipped.stdout.is_some(), clipped.stderr.is_some()),
            (None, None),
            page_bytes,
            clipped.visible_offsets,
        );
    }

    if req.options.filter_regex.is_some()
        && let Some(trunc) = detect_truncated_filter_hint(result, clipped.stdout, clipped.stderr)
    {
        let page_bytes = match compact_screen_budget {
            Some(screen_budget) => {
                let suggested = page_size(&trunc.streams, screen_budget);
                Some(suggested.min(req.options.tail_bytes.unwrap_or(suggested)))
            }
            None => req.options.tail_bytes,
        };
        emit_hint(
            result,
            (
                trunc.streams.contains(&"stdout"),
                trunc.streams.contains(&"stderr"),
            ),
            (trunc.stdout_offset, trunc.stderr_offset),
            page_bytes,
            clipped.visible_offsets,
        );
    }

    let Some(screen_budget) =
        compact_screen_budget.or_else(|| wire_budget.map(|w| w.max_wire_bytes))
    else {
        return;
    };

    let diagnostic_tail =
        !req.has_offsets() && req.needs_diagnostic_tail(result.get("wait_reason"));
    let paging = !diagnostic_tail && req.is_paging();
    let forward_filter = is_forward_default_filter(req, diagnostic_tail);

    let actual_len = compact_wire_len(result, !paging);
    if actual_len <= screen_budget && wire_budget.is_none_or(|wire| wire.fits(result, false)) {
        return;
    }

    let mut streams = Vec::new();
    if let Some((stdout_ch, stderr_ch)) = target.channels() {
        for (stream, ch, offset_key) in [
            ("stdout", stdout_ch, "stdout_offset"),
            ("stderr", stderr_ch, "stderr_offset"),
        ] {
            let readable = result
                .get(format!("{stream}_readable_bytes"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let Some(offset) = result.get(offset_key).and_then(Value::as_u64) else {
                continue;
            };
            let pending = !ch.is_finished()
                && (result["still_running"] == true || result["status"] == "running")
                && req.stream.unwrap_or_default().includes_name(stream)
                && !(stream == "stderr" && target.merge_stderr());
            if pending || (readable > 0 && !(paging && ch.is_finished() && offset >= readable)) {
                streams.push(stream);
            }
        }
    }
    if streams.is_empty() {
        return;
    }

    let page_bytes = page_size(&streams, screen_budget);
    let scalable_page = req.ready.is_none()
        && !req.wait_for_output
        && req.options.tail_lines.is_none()
        && result.get("command").is_none();
    let caller_budget = req
        .options
        .tail_bytes
        .or(body.render_opts.tail_bytes)
        .unwrap_or_else(configured_preview_bytes);
    let effective_page = if paging && scalable_page && page_bytes >= caller_budget {
        if caller_budget <= 64 {
            return;
        }
        let scaled = ((caller_budget as u128 * screen_budget as u128)
            / (actual_len.max(screen_budget + 1) as u128)) as usize;
        (scaled * 9 / 10).clamp(64, caller_budget - 1)
    } else if paging {
        page_bytes.min(caller_budget)
    } else {
        page_bytes
    };

    body.replay_page_bytes =
        (!paging && !forward_filter).then_some(effective_page.min(caller_budget));
    let include_stdout = streams.contains(&"stdout");
    let include_stderr = streams.contains(&"stderr");
    if forward_filter {
        let next = |stream| {
            result
                .as_object()
                .and_then(|map| forward_filter_next_offset(map, stream))
        };
        let stdout_offset = include_stdout.then(|| next("stdout")).flatten();
        let stderr_offset = include_stderr.then(|| next("stderr")).flatten();
        let hint_stdout = include_stdout && (stdout_offset.is_some() || clipped.stdout.is_some());
        let hint_stderr = include_stderr && (stderr_offset.is_some() || clipped.stderr.is_some());
        if hint_stdout || hint_stderr {
            emit_hint(
                result,
                (hint_stdout, hint_stderr),
                (stdout_offset, stderr_offset),
                Some(effective_page),
                clipped.visible_offsets,
            );
        }
    } else {
        let stream_offset = |included: bool, key: &str| -> Option<u64> {
            if !included {
                None
            } else if paging {
                result.get(key).and_then(Value::as_u64)
            } else {
                Some(0)
            }
        };
        let stdout_offset = stream_offset(include_stdout, "stdout_offset");
        let stderr_offset = stream_offset(include_stderr, "stderr_offset");
        emit_hint(
            result,
            (include_stdout, include_stderr),
            (stdout_offset, stderr_offset),
            Some(effective_page),
            // An oversized explicit page is retried at its original position.
            (
                req.options.visible_offset_bytes,
                req.options.stderr_visible_offset_bytes,
            ),
        );
    }

    // Only shrink an initial window here for an actual compact preview limit.
    // Wire-only reads can shed duplicate metadata before giving up any output.
    if compact_screen_budget.is_some()
        && !paging
        && !body.render_opts.summary
        && req.compact != Some(false)
    {
        let fit_ctx = SnapshotFitCtx {
            target,
            req,
            prepared,
            render_opts: &body.render_opts,
            observation: &body.observation,
            pages_snapshot: body.pages_snapshot.as_ref(),
            handle: &handle,
            streams: &streams,
            effective_page,
            screen_budget,
            forward_filter,
            wire_budget,
        };
        fit_default_snapshot_in_place(&fit_ctx, result, &mut body.resume);
    }
}

struct FittedSnapshot {
    payload: Value,
    resume: ReadResume,
}

fn render_snapshot_value(ctx: &SnapshotFitCtx<'_>, tail_bytes: usize) -> FittedSnapshot {
    let mut opts = ctx.render_opts.clone();
    opts.tail_bytes = Some(tail_bytes);
    let pages = match ctx.pages_snapshot {
        Some(snap) => Some(snap.render(tail_bytes)),
        None => {
            select_pages_with_snapshot(
                ctx.target,
                ctx.req,
                ctx.prepared.filter_pattern.as_ref(),
                (None, None),
                Some(tail_bytes),
                opts.strip_ansi,
                false,
            )
            .0
        }
    };
    let mut resume = ReadResume::from_pages(pages.as_ref());
    let mut map = build_target_payload(ctx.target, &opts, pages.as_ref());
    for (k, v) in ctx.observation {
        map.insert(k.clone(), v.clone());
    }
    let include_stdout = ctx.streams.contains(&"stdout");
    let include_stderr = ctx.streams.contains(&"stderr");
    let (hint_stdout, hint_stderr, stdout_offset, stderr_offset) = if ctx.forward_filter {
        let stdout_next = include_stdout
            .then(|| forward_filter_next_offset(&map, "stdout"))
            .flatten();
        let stderr_next = include_stderr
            .then(|| forward_filter_next_offset(&map, "stderr"))
            .flatten();
        (
            include_stdout && (stdout_next.is_some() || resume.stdout.is_some()),
            include_stderr && (stderr_next.is_some() || resume.stderr.is_some()),
            stdout_next,
            stderr_next,
        )
    } else {
        (include_stdout, include_stderr, Some(0), Some(0))
    };
    if hint_stdout || hint_stderr {
        resume.stdout = resume.stdout.or(stdout_offset).filter(|_| hint_stdout);
        resume.stderr = resume.stderr.or(stderr_offset).filter(|_| hint_stderr);
        resume.page_bytes = Some(ctx.effective_page);
        let hint = ReadHintArgs::for_streams(
            ctx.handle.clone(),
            (hint_stdout, hint_stderr),
            (resume.stdout, resume.stderr),
            (None, None),
            resume.page_bytes,
            opts.strip_ansi,
        )
        .with_read_options(&ctx.req.options)
        .hint(resume.visible_offsets);
        map.insert("read_hint".to_string(), json!(hint));
    }
    FittedSnapshot {
        payload: Value::Object(map),
        resume,
    }
}

/// Re-read and shrink a default-snapshot (`offset_bytes == None && stderr_offset_bytes == None`)
/// `log_read` / `job_wait` response in place so the rendered payload (including `read_hint`)
/// fits within `ctx.screen_budget`.
fn fit_default_snapshot_in_place(
    ctx: &SnapshotFitCtx<'_>,
    result: &mut Value,
    resume: &mut ReadResume,
) {
    let max_readable = ctx
        .streams
        .iter()
        .filter_map(|s| {
            result
                .get(format!("{s}_readable_bytes"))
                .and_then(Value::as_u64)
        })
        .max()
        .unwrap_or(0) as usize;
    let initial_tail = ctx
        .render_opts
        .tail_bytes
        .unwrap_or_else(configured_preview_bytes);
    let mut hi = max_readable
        .min(initial_tail)
        .min(ctx.screen_budget.saturating_mul(2))
        .saturating_sub(1);
    if hi == 0 {
        return;
    }

    let mut lo = 64.min(hi);
    let mut best = render_snapshot_value(ctx, lo);
    let use_strict = if compact_wire_len(&best.payload, false) <= ctx.screen_budget {
        true
    } else if compact_wire_len(&best.payload, true) <= ctx.screen_budget {
        false
    } else {
        lo = 1;
        let min_val = render_snapshot_value(ctx, lo);
        if compact_wire_len(&min_val.payload, false) <= ctx.screen_budget {
            best = min_val;
            true
        } else if compact_wire_len(&min_val.payload, true) <= ctx.screen_budget {
            best = min_val;
            false
        } else {
            return;
        }
    };

    let omit_redundant = !use_strict;
    let try_tail = |tail_bytes: usize| {
        let val = render_snapshot_value(ctx, tail_bytes);
        (compact_wire_len(&val.payload, omit_redundant) <= ctx.screen_budget
            && ctx
                .wire_budget
                .is_none_or(|wire| wire.fits(&val.payload, false)))
        .then_some(val)
    };

    let probe = (hi.saturating_sub(lo) > FIT_SEARCH_TOLERANCE)
        .then(|| ctx.effective_page.clamp(lo + 1, hi));
    let fitted = binary_search_budget(&mut lo, &mut hi, best, probe, try_tail);
    *result = fitted.payload;
    *resume = fitted.resume;
}
