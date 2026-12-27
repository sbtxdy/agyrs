//! Final wire-budget fitting for paged log reads.

use super::{PreparedRead, ReadBody, ReadJobRequest, ReadResume, forward_log_pages};
use crate::jobs::read_pages::select_pages_with_snapshot;
use crate::jobs::service::build_target_payload;
use crate::shared::present::{
    FIT_SEARCH_TOLERANCE, ShellWireBudget, binary_search_budget, compact_object, estimate_fit_probe,
};
use crate::shared::settings::configured_preview_bytes;
use serde_json::{Map, Value};

/// Fit the actual response, including the cursor. Even the first filtered read is a
/// forward page. Clipping its text after computing the offsets skips matches.
pub(super) fn finish_read(
    req: &ReadJobRequest,
    prepared: &PreparedRead,
    mut body: ReadBody,
    wire_budget: Option<ShellWireBudget>,
    add_cursor: bool,
) -> Value {
    let target = &prepared.target;
    let finish = |page: &mut ReadBody| {
        if add_cursor {
            let metadata = crate::jobs::read_pages::continuation(req, target, page);
            if let (Some(map), Value::Object(metadata)) = (page.payload.as_object_mut(), metadata) {
                if wire_budget.is_some() && !page.raw_window_skipped {
                    sync_read_hint_with_cursor(map, &metadata);
                }
                map.extend(metadata);
            }
        }
    };
    // A complete unfitted window may need a hint again after a shorter render.
    let read_hint = body.payload.get("read_hint").cloned();
    finish(&mut body);
    let Some(wire) = wire_budget else {
        return body.payload;
    };
    if body.render_opts.summary || body.raw_window_skipped || wire.fits(&body.payload, false) {
        return body.payload;
    }
    let initial = body
        .render_opts
        .tail_bytes
        .or(body.page_tail_bytes)
        .unwrap_or_else(configured_preview_bytes);
    if initial == 0 {
        return body.payload;
    }
    let render = |tail_bytes: usize| -> Value {
        let mut opts = body.render_opts.clone();
        opts.tail_bytes = Some(tail_bytes);
        // A first-page filter is forward, whereas passing tail_bytes without offsets
        // to a fresh scan would reverse the selection. Reuse the original snapshot.
        let pages = if let Some(snapshot) = &body.pages_snapshot {
            Some(snapshot.render(tail_bytes))
        } else if opts.strip_ansi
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
        if let Some(hint) = &read_hint {
            map.insert("read_hint".to_string(), hint.clone());
        }
        let mut page = ReadBody {
            payload: Value::Object(map),
            resume: ReadResume::from_pages(pages.as_ref()),
            render_opts: opts,
            observation: Map::new(),
            pages_snapshot: None,
            page_tail_bytes: Some(tail_bytes),
            replay_page_bytes: body.replay_page_bytes,
            raw_window_skipped: false,
        };
        finish(&mut page);
        page.payload
    };

    let search_fit = |budget: ShellWireBudget, brief: bool| {
        let page = |bytes| {
            let mut candidate = render(bytes);
            if brief {
                trim_page_metadata(&mut candidate);
            }
            candidate
        };
        let try_page = |bytes| {
            let candidate = page(bytes);
            budget.fits(&candidate, false).then_some(candidate)
        };
        let mut hi = initial.min(budget.max_wire_bytes);
        // A forward page need not spend more room on a second copy of its
        // cursor than on output. Keep the initial preview's replay hint.
        let mut lo = if brief {
            1
        } else {
            let duplicate = read_hint
                .as_ref()
                .and_then(Value::as_str)
                .filter(|_| req.is_paging() && add_cursor)
                .map_or(0, str::len);
            hi.min(FIT_SEARCH_TOLERANCE.max(duplicate))
        };
        let first = page(lo);
        let used = budget.measured_bytes(&first, false);
        if used > budget.max_wire_bytes {
            return None;
        }
        // Raw pages commonly have one byte per character. Probe the remaining
        // frame capacity once, falling back to bisection for escaping/encoding.
        if !body.render_opts.strip_ansi
            && budget.selected_stream.is_some()
            && let Some(probe) = estimate_fit_probe(
                lo,
                hi,
                budget.max_wire_bytes,
                used,
                1 + usize::from(budget.include_structured),
            )
        {
            if let Some(candidate) = try_page(probe) {
                return Some(candidate);
            }
            hi = probe - 1;
        }
        Some(binary_search_budget(
            &mut lo, &mut hi, first, None, try_page,
        ))
    };

    if let Some(page) = search_fit(wire, false) {
        return page;
    }
    // The MCP wrapper may omit the structured duplicate on small hosts.
    let text_only = wire.without_structured();
    if wire.include_structured {
        if text_only.fits(&body.payload, false) {
            return body.payload;
        }
        if let Some(page) = search_fit(text_only, false) {
            return page;
        }
    }
    // At 1 KiB even an empty non-compact page can exceed the cap. Keep both
    // streams and their exact positions ahead of repeated job metadata.
    trim_page_metadata(&mut body.payload);
    if text_only.fits(&body.payload, false) {
        return body.payload;
    }
    if let Some(page) = search_fit(text_only, true) {
        return page;
    }
    // A large filter may itself exceed the entire frame. Never let a generic
    // text clip advertise the original offsets or a successful final page.
    let mut page = body.payload;
    if let Some(map) = page.as_object_mut() {
        map.retain(|k, _| {
            matches!(
                k.as_str(),
                "job_id" | "log_id" | "exit_code" | "status" | "wait_reason" | "timed_out"
            )
        });
        map.insert("truncated".into(), Value::Bool(true));
        map.insert("complete".into(), Value::Bool(false));
        let hint = if add_cursor {
            "Retry log_read at the same offset with one stream or a shorter filter. The page and cursor exceed AGYRS_MAX_INLINE_BYTES."
        } else {
            "The response exceeds AGYRS_MAX_INLINE_BYTES. Request one stream or a shorter filter."
        };
        map.insert("hint".into(), Value::String(hint.into()));
    }
    page
}

fn trim_page_metadata(payload: &mut Value) {
    let Some(map) = payload.as_object_mut() else {
        return;
    };
    *map = compact_object(std::mem::take(map), false);
    if map.get("cursor").is_some_and(Value::is_object)
        || map.get("complete") == Some(&Value::Bool(true))
    {
        map.shift_remove("read_hint");
    }
    for key in [
        "command",
        "cwd",
        "shell",
        "pid",
        "mode",
        "started_at",
        "ended_at",
        "duration_ms",
        "timeout_ms",
        "log_path",
        "stdout_log_path",
        "stderr_log_path",
        "audit_id",
        "stdout_readable_bytes",
        "stderr_readable_bytes",
    ] {
        map.shift_remove(key);
    }
    map.insert("summary_truncated".into(), Value::Bool(true));
}

fn sync_read_hint_with_cursor(payload: &mut Map<String, Value>, metadata: &Map<String, Value>) {
    // A cursor is sufficient continuation metadata for pages that already fit. Preserve the
    // compact response shape by only rewriting a hint when the regular read fitter emitted one.
    if !payload.contains_key("read_hint") {
        return;
    }
    let Some(cursor) = metadata.get("cursor").and_then(Value::as_object) else {
        // An interrupted capture may be incomplete with no more retained bytes.
        // Replaying a preview hint would just return the same bytes again.
        payload.shift_remove("read_hint");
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

#[cfg(test)]
mod tests {
    use super::super::{
        ReadJobRequest, ReadPreparedOptions, prepare_read, read_prepared_job_with_wire,
        tests::finished_log,
    };
    use crate::jobs::service::{ReadOptions, test_support::test_registry};
    use crate::output::{OutputChannel, StreamEncoding};
    use crate::shared::present::ShellWireBudget;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn noncompact_filtered_wire_pages_stay_forward_from_the_first_hit() {
        let registry = test_registry();
        let stdout = OutputChannel::new(StreamEncoding::Auto, true);
        let mut expected = String::new();
        for index in 0..80 {
            let line = format!("ERROR {index:03}: {}\n", "x".repeat(64));
            stdout.push(b"ignore\n");
            stdout.push(line.as_bytes());
            expected.push_str(&line);
        }
        stdout.finish();
        let log = registry.register_log(finished_log(
            "forward-wire",
            stdout,
            OutputChannel::new(StreamEncoding::Auto, true),
            1,
        ));
        // With only a stderr offset, stdout must still start at its first match.
        for stderr_offset_bytes in [None, Some(0)] {
            let mut req = ReadJobRequest {
                stderr_offset_bytes,
                log_id: Some(log.log_id.clone()),
                compact: Some(false),
                options: ReadOptions {
                    filter_regex: Some("ERROR".to_owned()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let wire = ShellWireBudget::new(2048, false, false);
            let mut actual = String::new();
            loop {
                let page = read_prepared_job_with_wire(
                    &req,
                    &registry,
                    prepare_read(&req, &registry).unwrap(),
                    CancellationToken::new(),
                    ReadPreparedOptions {
                        heartbeat: None,
                        compact_screen_budget: None,
                        compactor: None,
                        wire_budget: Some(wire),
                    },
                )
                .await;
                assert!(wire.fits(&page, false), "{page}");
                actual.push_str(page["stdout"].as_str().unwrap());
                assert!(expected.starts_with(&actual), "{page}");
                if page["complete"] == true {
                    assert!(page["cursor"].is_null());
                    break;
                }
                let args = &page["cursor"]["arguments"];
                assert_eq!(args["options"]["filter_regex"], "ERROR", "{page}");
                let previous = req.offset_bytes.unwrap_or(0);
                req = serde_json::from_value(args.clone()).unwrap();
                assert!(
                    req.offset_bytes.is_some_and(|next| next > previous),
                    "{page}"
                );
            }
            assert_eq!(actual, expected);
        }
    }
}
