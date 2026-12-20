//! Final wire-budget fitting for paged log reads.

use super::{PreparedRead, ReadBody, ReadJobRequest, ReadResume, forward_log_pages};
use crate::jobs::read_pages::select_pages_with_snapshot;
use crate::jobs::service::build_target_payload;
use crate::shared::present::ShellWireBudget;
use crate::shared::settings::configured_preview_bytes;
use serde_json::{Map, Value};

/// Re-render a paged log window when JSON escaping or structuredContent duplication makes the
/// initially suggested raw page exceed the final MCP wire budget. The next byte offset is rebuilt
/// from the shorter page so continuation never skips bytes.
pub(super) fn refit_paged_body_to_wire(
    req: &ReadJobRequest,
    prepared: &PreparedRead,
    body: &mut ReadBody,
    wire_budget: Option<ShellWireBudget>,
    add_cursor: bool,
) {
    let Some(wire) = wire_budget else { return };
    if !req.is_paging() || body.render_opts.summary || body.raw_window_skipped {
        return;
    }
    let target = &prepared.target;
    // `add_cursor` appends continuation metadata after this function returns. Probe that final
    // shape before deciding the page already fits, otherwise the wrapper can clip the page after
    // its offsets were computed.
    let final_payload = if add_cursor {
        let cursor_body = ReadBody {
            payload: body.payload.clone(),
            resume: body.resume.clone(),
            render_opts: body.render_opts.clone(),
            observation: Map::new(),
            pages_snapshot: None,
            page_tail_bytes: body.page_tail_bytes,
            raw_window_skipped: false,
        };
        let mut payload = cursor_body.payload.clone();
        if let (Some(map), Value::Object(metadata)) = (
            payload.as_object_mut(),
            crate::jobs::read_pages::continuation(req, target, &cursor_body),
        ) {
            sync_read_hint_with_cursor(map, &metadata);
            map.extend(metadata);
        }
        payload
    } else {
        body.payload.clone()
    };
    if wire.fits(&final_payload, false) {
        return;
    }
    let initial = body
        .render_opts
        .tail_bytes
        .or(body.page_tail_bytes)
        .unwrap_or_else(configured_preview_bytes);
    if initial == 0 {
        return;
    }
    let render = |tail_bytes: usize| -> (Value, ReadResume) {
        let mut opts = body.render_opts.clone();
        opts.tail_bytes = Some(tail_bytes);
        let pages = if opts.strip_ansi
            && req.options.filter_regex.is_none()
            && req.options.tail_lines.is_none()
            && (opts.offset_bytes.is_some() || opts.stderr_offset_bytes.is_some())
        {
            forward_log_pages(target, &opts, &req.options)
        } else {
            select_pages_with_snapshot(
                target,
                req,
                prepared.filter_pattern.as_ref(),
                (opts.offset_bytes, opts.stderr_offset_bytes),
                Some(tail_bytes),
                opts.strip_ansi,
                false,
            )
            .0
        };
        let mut map = build_target_payload(target, &opts, pages.as_ref());
        for (k, v) in &body.observation {
            map.insert(k.clone(), v.clone());
        }
        // Preserve the hint emitted by the regular fit path. The cursor is added below and both
        // pieces are measured together, matching the payload returned by read_prepared_job.
        if let Some(hint) = body.payload.get("read_hint") {
            map.insert("read_hint".to_string(), hint.clone());
        }
        let resume = ReadResume::from_pages(pages.as_ref());
        let mut payload = Value::Object(map);
        if add_cursor {
            let cursor_body = ReadBody {
                payload: payload.clone(),
                resume: resume.clone(),
                render_opts: opts,
                observation: Map::new(),
                pages_snapshot: None,
                page_tail_bytes: Some(tail_bytes),
                raw_window_skipped: false,
            };
            if let (Some(map), Value::Object(metadata)) = (
                payload.as_object_mut(),
                crate::jobs::read_pages::continuation(req, target, &cursor_body),
            ) {
                sync_read_hint_with_cursor(map, &metadata);
                map.extend(metadata);
            }
        }
        (payload, resume)
    };

    let search_fit = |budget: ShellWireBudget| -> Option<(Value, ReadResume, usize)> {
        let mut lo = 1usize;
        let mut hi = initial;
        let mut best: Option<(Value, ReadResume, usize)> = None;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let (candidate, resume) = render(mid);
            if budget.fits(&candidate, false) {
                best = Some((candidate, resume, mid));
                lo = mid.saturating_add(1);
            } else {
                hi = mid.saturating_sub(1);
            }
        }
        best
    };

    let mut best = search_fit(wire);
    // When a structuredContent-enabled host has a tight cap (e.g. 1 KiB), even a 1-byte page
    // cannot fit twice (text + structuredContent). The outer MCP wrapper drops structuredContent
    // once the combined envelope exceeds the host limit, so refit against that text-only wire
    // budget here so `next_offset`, `remaining`, `complete`, and `cursor` stay exact instead of
    // handing an oversized page to emergency wrapper clipping.
    if best.is_none() && wire.include_structured {
        let text_only = wire.without_structured();
        if text_only.fits(&final_payload, false) {
            return;
        }
        best = search_fit(text_only);
    }
    if let Some((payload, resume, tail_bytes)) = best {
        body.payload = payload;
        body.resume = resume;
        body.render_opts.tail_bytes = Some(tail_bytes);
        body.page_tail_bytes = Some(tail_bytes);
    }
}

pub(super) fn sync_read_hint_with_cursor(
    payload: &mut Map<String, Value>,
    metadata: &Map<String, Value>,
) {
    // A cursor is sufficient continuation metadata for pages that already fit. Preserve the
    // compact response shape by only rewriting a hint when the regular read fitter emitted one.
    if !payload.contains_key("read_hint") {
        return;
    }
    let Some(cursor) = metadata.get("cursor").and_then(Value::as_object) else {
        return;
    };
    let (Some(tool), Some(arguments)) = (
        cursor.get("tool").and_then(Value::as_str),
        cursor.get("arguments"),
    ) else {
        return;
    };
    let hint = format!(
        "{tool} {}",
        serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string())
    );
    payload.insert("read_hint".to_string(), Value::String(hint));
}
