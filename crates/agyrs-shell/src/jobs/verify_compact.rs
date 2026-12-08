//! Host-injected build/test output compaction (`options.verify_compact`) for `log_read`
//! and `job_wait`, including inherited foreground handoff compaction.

use crate::jobs::read::{ReadBody, ReadJobRequest};
use crate::jobs::service::{ReadTarget, StreamSelection, suggested_log_page_bytes_with_encoding};
use crate::output::{
    BuildOutputCompactor, CompactChannelsArgs, DigestChannelsArgs, OutputChannel, ReadHintArgs,
    ReadHintHandle, build_read_hint, compact_channels_to_budget, digest_channels_to_budget,
    shrink_digest_with, shrink_verify_summary_with,
};
use crate::shared::present::compact_wire_len;
use serde_json::{Map, Value, json};
use std::path::Path;

const MISSING_COMPACTOR_WARN: &str =
    "options.verify_compact requires the unified agyrs binary; returning standard preview.";

fn push_missing_compactor_warning(body: &mut ReadBody) {
    let mut warnings = body
        .payload
        .get("warnings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !warnings
        .iter()
        .any(|w| w.as_str() == Some(MISSING_COMPACTOR_WARN))
    {
        warnings.push(json!(MISSING_COMPACTOR_WARN));
    }
    let val = Value::Array(warnings);
    if let Some(obj) = body.payload.as_object_mut() {
        obj.insert("warnings".to_string(), val.clone());
    }
    body.observation.insert("warnings".to_string(), val);
}

fn build_compacted_payload(
    base: &Value,
    read_hint: Option<&str>,
    field: &str,
    summary: Option<&str>,
) -> Value {
    let mut obj = base.as_object().cloned().unwrap_or_else(Map::new);
    for key in [
        "stdout",
        "stderr",
        "stdout_tail",
        "stderr_tail",
        "stdout_offset",
        "next_offset",
        "stderr_offset",
        "next_stderr_offset",
        "verify_summary",
        "digest",
    ] {
        obj.remove(key);
    }
    if let Some(hint) = read_hint {
        obj.insert("read_hint".to_string(), json!(hint));
    }
    if let Some(text) = summary {
        obj.insert(field.to_string(), json!(text));
    }
    Value::Object(obj)
}

fn matches_verify_compact_request(
    target: &ReadTarget,
    req: &ReadJobRequest,
    is_running: bool,
) -> bool {
    let failed = match target {
        ReadTarget::Job(job) => {
            let snap = job.state_snapshot();
            snap.exit_code != Some(0)
                || snap.killed_by.is_some()
                || snap.kill_failed
                || snap.timed_out
        }
        ReadTarget::Log(log) => log.failed,
        ReadTarget::Missing => return false,
    };
    let explicit = req
        .options
        .verify_compact
        .unwrap_or_default()
        .applies(failed);
    let inherited = req.options.verify_compact.is_none()
        && matches!(
            target,
            ReadTarget::Job(job) if job.default_verify_compact().applies(failed) && !is_running
        )
        && !req.wait_for_output
        && req.offset_bytes.is_none()
        && req.stderr_offset_bytes.is_none()
        && req.options.filter_regex.is_none()
        && req.options.tail_bytes.is_none()
        && req.options.tail_lines.is_none()
        && req.options.context_lines.is_none()
        && req.options.max_matches.is_none()
        && req.options.digest != Some(true);
    explicit || inherited
}

struct TargetStreamInfo<'a> {
    stdout: &'a OutputChannel,
    stderr: &'a OutputChannel,
    merge_stderr: bool,
    exit_code: Option<i32>,
    timed_out: bool,
    cwd: &'a str,
    raw_hint: Option<String>,
    include_stdout: bool,
    include_stderr: bool,
}

fn extract_target_streams<'a>(
    target: &'a ReadTarget,
    req: &ReadJobRequest,
    compact_screen_budget: Option<usize>,
) -> Option<TargetStreamInfo<'a>> {
    let (stdout, stderr, merge_stderr, exit_code, timed_out, cwd, handle) = match target {
        ReadTarget::Job(job) => {
            let snap = job.state_snapshot();
            (
                job.handle.stdout(),
                job.handle.stderr(),
                job.handle.merge_stderr(),
                snap.exit_code,
                snap.timed_out,
                job.cwd.as_str(),
                ReadHintHandle::JobId(job.job_id.clone()),
            )
        }
        ReadTarget::Log(log) => (
            &log.stdout,
            &log.stderr,
            log.merge_stderr,
            Some(log.exit_code),
            log.timed_out,
            log.cwd.as_str(),
            ReadHintHandle::LogId(log.log_id.clone()),
        ),
        ReadTarget::Missing => return None,
    };

    let sel = req.stream.unwrap_or(StreamSelection::Both);
    let include_stdout = sel.includes_stdout();
    let include_stderr = sel.includes_stderr() && !merge_stderr;
    let mut raw_streams = Vec::with_capacity(2);
    if include_stdout && stdout.readable_bytes() > 0 {
        raw_streams.push("stdout");
    }
    if include_stderr && stderr.readable_bytes() > 0 {
        raw_streams.push("stderr");
    }

    let raw_hint = (!raw_streams.is_empty()).then(|| {
        let page_bytes = compact_screen_budget.map(|budget| {
            suggested_log_page_bytes_with_encoding(
                target,
                &raw_streams,
                budget,
                req.options.encoding,
            )
        });
        build_read_hint(
            &ReadHintArgs::for_streams(
                handle,
                (
                    raw_streams.contains(&"stdout"),
                    raw_streams.contains(&"stderr"),
                ),
                (Some(0), Some(0)),
                (None, None),
                page_bytes,
                req.options.effective_strip_ansi(),
            )
            .with_encoding(req.options.encoding),
        )
    });

    Some(TargetStreamInfo {
        stdout,
        stderr,
        merge_stderr,
        exit_code,
        timed_out,
        cwd,
        raw_hint,
        include_stdout,
        include_stderr,
    })
}

fn finalize_compacted_field(
    body: &mut ReadBody,
    raw_hint: Option<&str>,
    field: &str,
    summary: String,
    compact_screen_budget: Option<usize>,
) {
    let mut next_payload = build_compacted_payload(&body.payload, raw_hint, field, Some(&summary));
    if let Some(budget) = compact_screen_budget {
        let measure = |cand: Option<&str>| {
            compact_wire_len(
                &build_compacted_payload(&body.payload, raw_hint, field, cand),
                false,
            )
        };
        let adjusted = if field == "digest" {
            shrink_digest_with(&summary, budget, measure)
        } else {
            shrink_verify_summary_with(&summary, budget, measure)
        };
        if let Some(adjusted) = adjusted
            && let Some(obj) = next_payload.as_object_mut()
        {
            match adjusted {
                Some(clipped) => {
                    obj.insert(field.to_string(), json!(clipped));
                }
                None => {
                    obj.remove(field);
                }
            }
        }
    }
    body.payload = next_payload;
}

/// Returns `true` when `read_target_body` can safely skip raw window decoding for `options.digest`.
pub(super) fn will_attempt_digest(
    target: &ReadTarget,
    req: &ReadJobRequest,
    summary: bool,
) -> bool {
    !summary
        && req.ready.is_none()
        && req.options.digest == Some(true)
        && !matches!(target, ReadTarget::Missing)
}

/// Returns `true` when `read_target_body` can safely skip redundant raw window decoding
/// because `maybe_apply_verify_compact` is eligible to compact the already-settled target.
pub(super) fn will_attempt_verify_compact(
    target: &ReadTarget,
    req: &ReadJobRequest,
    summary: bool,
    has_compactor: bool,
) -> bool {
    if !has_compactor
        || summary
        || req.ready.is_some()
        || req.options.verify_compact == Some(crate::exec::VerifyCompact::Off)
    {
        return false;
    }
    let settled = match target {
        ReadTarget::Log(_) => true,
        ReadTarget::Job(job) => !job.is_running(),
        ReadTarget::Missing => false,
    };
    settled && matches_verify_compact_request(target, req, false)
}

/// Apply `verify_compact` to `body.payload` when explicitly requested on `log_read` / `job_wait`
/// or inherited from a foreground handoff once that job finishes.
///
/// Returns `true` when `verify_summary` replaced raw `stdout`/`stderr` previews (and attached
/// any raw `read_hint`) so callers skip `attach_job_read_hint` and `fit_default_snapshot_in_place`.
pub(super) fn maybe_apply_verify_compact(
    target: &ReadTarget,
    req: &ReadJobRequest,
    body: &mut ReadBody,
    compact_screen_budget: Option<usize>,
    compactor: Option<&dyn BuildOutputCompactor>,
) -> bool {
    if req.options.verify_compact == Some(crate::exec::VerifyCompact::Off)
        || body.render_opts.summary
    {
        return false;
    }
    let explicit = req.options.verify_compact.unwrap_or_default().applies(true);
    let is_running = body.payload.get("still_running").and_then(Value::as_bool) == Some(true)
        || matches!(target, ReadTarget::Job(job) if job.is_running());
    if !matches_verify_compact_request(target, req, is_running) || is_running {
        return false;
    }

    let Some(compactor) = compactor else {
        if explicit {
            push_missing_compactor_warning(body);
        }
        return false;
    };

    let Some(info) = extract_target_streams(target, req, compact_screen_budget) else {
        return false;
    };
    let raw_hint = info.raw_hint;

    let Some(summary) = compact_channels_to_budget(
        &CompactChannelsArgs {
            stdout: info.stdout,
            stderr: info.stderr,
            merge_stderr: info.merge_stderr,
            include_stdout: info.include_stdout,
            include_stderr: info.include_stderr,
            exit_code: info.exit_code,
            timed_out: info.timed_out,
            cwd: Path::new(info.cwd),
            compactor,
            screen_budget: compact_screen_budget,
            encoding: req.options.encoding,
        },
        |cand| {
            let probed = build_compacted_payload(
                &body.payload,
                raw_hint.as_deref(),
                "verify_summary",
                Some(cand),
            );
            compact_wire_len(&probed, false)
        },
    ) else {
        return false;
    };

    finalize_compacted_field(
        body,
        raw_hint.as_deref(),
        "verify_summary",
        summary,
        compact_screen_budget,
    );
    true
}

/// Apply structured `options.digest` onto `body.payload` for `log_read`.
pub(super) fn maybe_apply_digest(
    target: &ReadTarget,
    req: &ReadJobRequest,
    body: &mut ReadBody,
    compact_screen_budget: Option<usize>,
) -> bool {
    if req.options.digest != Some(true) || body.render_opts.summary {
        return false;
    }
    let Some(info) = extract_target_streams(target, req, compact_screen_budget) else {
        return false;
    };
    let raw_hint = info.raw_hint;

    let Some(digest) = digest_channels_to_budget(
        &DigestChannelsArgs {
            stdout: info.stdout,
            stderr: info.stderr,
            merge_stderr: info.merge_stderr,
            include_stdout: info.include_stdout,
            include_stderr: info.include_stderr,
            strip_ansi: req.options.effective_strip_ansi(),
            screen_budget: compact_screen_budget,
            encoding: req.options.encoding,
        },
        |cand| {
            let probed =
                build_compacted_payload(&body.payload, raw_hint.as_deref(), "digest", Some(cand));
            compact_wire_len(&probed, false)
        },
    ) else {
        return false;
    };

    finalize_compacted_field(
        body,
        raw_hint.as_deref(),
        "digest",
        digest,
        compact_screen_budget,
    );
    true
}
