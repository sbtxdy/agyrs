//! Host-injected build/test output compaction (`options.verify_compact`) for `log_read`
//! and `job_wait`, including inherited foreground handoff compaction.

use crate::jobs::read::{ReadBody, ReadJobRequest, active_paging_streams};
use crate::jobs::registry::JobStatus;
use crate::jobs::service::{ReadTarget, suggested_log_page_bytes_with_encoding};
use crate::output::{
    BuildOutputCompactor, CompactChannelsArgs, DigestChannelsArgs, MISSING_COMPACTOR_WARN,
    ReadHintArgs, build_read_hint, compact_channels_to_budget, digest_channels_to_budget,
    shrink_summary_with,
};
use crate::shared::present::compact_wire_len;
use serde_json::{Value, json};
use std::path::Path;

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

fn summary_payload(base: &Value, read_hint: Option<String>) -> Value {
    let mut obj = base.as_object().cloned().unwrap_or_default();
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
        obj.insert("read_hint".to_string(), Value::String(hint));
    }
    Value::Object(obj)
}

struct Verification<'a> {
    exit_code: Option<i32>,
    timed_out: bool,
    cwd: &'a Path,
}

/// Only a completed job may inherit its foreground policy. A raw read (including
/// a continuation at offset zero) or an explicit mode always overrides inheritance.
fn requested_verification<'a>(
    target: &'a ReadTarget,
    req: &ReadJobRequest,
) -> Option<Verification<'a>> {
    let mode = match (req.options.verify_compact, target) {
        (Some(mode), _) => mode,
        (None, ReadTarget::Job(job)) if !req.wait_for_output && !req.selects_partial_output() => {
            job.default_verify_compact()
        }
        _ => return None,
    };
    if !mode.applies(true) {
        return None;
    }
    match target {
        ReadTarget::Job(job) => {
            let snap = job.state_snapshot();
            let failed = snap.exit_code != Some(0)
                || snap.killed_by.is_some()
                || snap.kill_failed
                || snap.timed_out;
            (snap.status != JobStatus::Running && mode.applies(failed)).then_some(Verification {
                exit_code: snap.exit_code,
                timed_out: snap.timed_out,
                cwd: Path::new(&job.cwd),
            })
        }
        ReadTarget::Log(log) if mode.applies(log.failed) => Some(Verification {
            exit_code: Some(log.exit_code),
            timed_out: log.timed_out,
            cwd: Path::new(&log.cwd),
        }),
        _ => None,
    }
}

fn raw_read_hint(
    target: &ReadTarget,
    req: &ReadJobRequest,
    compact_screen_budget: Option<usize>,
) -> Option<String> {
    let streams = active_paging_streams(target, req, None, None);
    if streams.is_empty() {
        return None;
    }
    let page_bytes = compact_screen_budget.map(|budget| {
        suggested_log_page_bytes_with_encoding(target, &streams, budget, req.options.encoding)
    });
    Some(build_read_hint(
        &ReadHintArgs::for_streams(
            target.read_hint_handle()?,
            (streams.contains(&"stdout"), streams.contains(&"stderr")),
            (Some(0), Some(0)),
            (None, None),
            page_bytes,
            req.options.effective_strip_ansi(),
        )
        .with_encoding(req.options.encoding),
    ))
}

/// Returns `true` when `read_target_body` can safely skip raw window decoding because
/// `maybe_apply_summary` will attempt either `verify_compact` or `digest`.
pub(super) fn will_attempt_summary(
    target: &ReadTarget,
    req: &ReadJobRequest,
    summary: bool,
    has_compactor: bool,
) -> bool {
    if summary || req.ready.is_some() || matches!(target, ReadTarget::Missing) {
        return false;
    }
    req.options.digest == Some(true)
        || (has_compactor && requested_verification(target, req).is_some())
}

/// Apply `verify_compact` or `digest` to `body.payload` when requested (or inherited from a
/// foreground handoff once that job finishes).
///
/// Returns `true` when `verify_summary`/`digest` replaced raw `stdout`/`stderr` previews (and
/// attached any raw `read_hint`) so callers skip `attach_job_read_hint` and `fit_default_snapshot_in_place`.
pub(super) fn maybe_apply_summary(
    target: &ReadTarget,
    req: &ReadJobRequest,
    body: &mut ReadBody,
    compact_screen_budget: Option<usize>,
    compactor: Option<&dyn BuildOutputCompactor>,
) -> bool {
    if body.render_opts.summary {
        return false;
    }
    let (field, verify) = if req.options.digest == Some(true) {
        ("digest", None)
    } else {
        if body.payload["still_running"] == true {
            return false;
        }
        let Some(input) = requested_verification(target, req) else {
            return false;
        };
        let Some(compactor) = compactor else {
            if req.options.verify_compact.is_some() {
                push_missing_compactor_warning(body);
            }
            return false;
        };
        ("verify_summary", Some((input, compactor)))
    };

    let Some((stdout, stderr)) = target.channels() else {
        return false;
    };
    let selection = req.stream.unwrap_or_default();
    let merge_stderr = target.merge_stderr();
    let include_stdout = selection.includes_stdout();
    let include_stderr = selection.includes_stderr() && !merge_stderr;
    let encoding = req.options.encoding;

    // Keep the original payload available if rendering declines. Fit both kinds
    // against the same metadata and exact raw replay hint used for delivery.
    let raw_hint = raw_read_hint(target, req, compact_screen_budget);
    let mut payload = summary_payload(&body.payload, raw_hint);
    let measure = |text: Option<&str>| {
        let mut probe = payload.clone();
        if let Some(text) = text {
            probe[field] = Value::String(text.to_owned());
        }
        compact_wire_len(&probe, false)
    };
    let measure_candidate = |text: &str| measure(Some(text));
    let rendered = if let Some((input, compactor)) = verify {
        compact_channels_to_budget(
            &CompactChannelsArgs {
                stdout,
                stderr,
                merge_stderr,
                include_stdout,
                include_stderr,
                exit_code: input.exit_code,
                timed_out: input.timed_out,
                cwd: input.cwd,
                compactor,
                screen_budget: compact_screen_budget,
                encoding,
            },
            measure_candidate,
        )
    } else {
        digest_channels_to_budget(
            &DigestChannelsArgs {
                stdout,
                stderr,
                merge_stderr,
                include_stdout,
                include_stderr,
                strip_ansi: req.options.effective_strip_ansi(),
                screen_budget: compact_screen_budget,
                encoding,
            },
            measure_candidate,
        )
    };
    let Some(summary) = rendered else {
        return false;
    };
    let adjusted =
        compact_screen_budget.and_then(|budget| shrink_summary_with(&summary, budget, measure));
    if let Some(text) = adjusted.unwrap_or(Some(summary)) {
        payload[field] = Value::String(text);
    }
    body.payload = payload;
    true
}
