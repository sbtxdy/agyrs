//! Protocol-independent `log_read` and `job_wait` request validation, paged/filtered
//! reading, missing-handle wrong-kind hints, and compact screen-budget `read_hint` guidance.

use crate::exec::{Heartbeat, validate_common_option_bounds};
use crate::jobs::outcomes::missing_handle_payload;
use crate::jobs::read_pages::{
    SelectedPagesSnapshot, attach_job_read_hint, select_pages_with_snapshot,
};
use crate::jobs::registry::{JobRegistry, wait_for_job_event};
use crate::jobs::service::{
    PayloadRenderOptions, ReadOptions, ReadTarget, ReadySpec, StreamSelection,
    build_target_payload, suggested_log_page_bytes_with_encoding,
};
use crate::jobs::text_wait::WaitOptions;
use crate::jobs::wait::{
    observe_readiness, validate_merged_readiness, validate_readiness, wait_for_new_output,
    with_heartbeat,
};
use crate::output::{BuildOutputCompactor, SpillReadLease, compile_log_pattern};
use crate::shared::limits::{
    COMPACT_SCREEN_BYTES, DEFAULT_JOB_WAIT_MS, MAX_JOB_WAIT_MS, MAX_MATCHES_CAP,
};
use crate::shared::settings::configured_preview_bytes;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Unified request parameters for `log_read` and `job_wait`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadJobRequest {
    #[serde(default)]
    pub failure_context: bool,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub log_id: Option<String>,
    #[serde(default)]
    pub stream: Option<StreamSelection>,
    #[serde(default)]
    pub offset_bytes: Option<u64>,
    #[serde(default)]
    pub stderr_offset_bytes: Option<u64>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    #[serde(default)]
    pub wait_for_output: bool,
    #[serde(default)]
    pub ready: Option<ReadySpec>,
    #[serde(default)]
    pub include_output: Option<bool>,
    #[serde(default)]
    pub include_command: Option<bool>,
    #[serde(default)]
    pub compact: Option<bool>,
    #[serde(default)]
    pub options: ReadOptions,
}

/// Validated request bundle with precompiled regexes ready for execution by [`read_prepared_job`].
#[derive(Debug, Clone)]
pub struct PreparedRead {
    pub target: ReadTarget,
    pub ready_pattern: Option<Regex>,
    pub filter_pattern: Option<Regex>,
    leases: Option<Arc<(SpillReadLease, SpillReadLease)>>,
}

impl PreparedRead {
    pub(crate) fn new(
        target: ReadTarget,
        ready_pattern: Option<Regex>,
        filter_pattern: Option<Regex>,
    ) -> Self {
        // A discard or an eviction can win between registry lookup and pinning.
        let leases = target.channels().and_then(|(stdout, stderr)| {
            Some(Arc::new((stdout.lease_spill()?, stderr.lease_spill()?)))
        });
        Self {
            target,
            ready_pattern,
            filter_pattern,
            leases,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ReadResume {
    pub(super) stdout: Option<u64>,
    pub(super) stderr: Option<u64>,
    pub(super) page_bytes: Option<usize>,
}

impl ReadResume {
    pub(super) fn is_empty(&self) -> bool {
        self.stdout.is_none() && self.stderr.is_none()
    }
}

fn validate_read_options(opts: &ReadOptions) -> Result<(), String> {
    validate_common_option_bounds(None, opts.tail_bytes, opts.tail_lines, opts.context_lines)?;
    if let Some(n) = opts.max_matches
        && (n == 0 || n > MAX_MATCHES_CAP)
    {
        return Err(format!(
            "options.max_matches must be between 1 and {MAX_MATCHES_CAP}."
        ));
    }
    Ok(())
}

/// Strictly validate `req` against stream selection, merged-stderr rules, wait-option mutual
/// exclusion, and precompile `filter_regex` / `ready.text` regexes.
pub fn prepare_read(req: &ReadJobRequest, registry: &JobRegistry) -> Result<PreparedRead, String> {
    let readiness = req.ready.is_some();
    let text_wait = req.ready.as_ref().is_some_and(|r| r.text.is_some());
    let has_abort = req
        .ready
        .as_ref()
        .is_some_and(|r| r.abort_on_text.is_some() || r.abort_on_error);
    let search = text_wait || has_abort;

    let ready_pattern = match req.ready.as_ref() {
        Some(ready) => validate_readiness(ready, false)?,
        None => None,
    };
    validate_read_options(&req.options)?;
    if req.options.verify_compact.unwrap_or_default().applies(true)
        && (req.options.filter_regex.is_some()
            || req.options.tail_bytes.is_some()
            || req.options.tail_lines.is_some()
            || req.options.context_lines.is_some()
            || req.options.max_matches.is_some()
            || req.offset_bytes.is_some()
            || req.stderr_offset_bytes.is_some()
            || req.include_output == Some(false))
    {
        return Err(
            "verify_compact cannot be combined with filter_regex, tail_bytes, tail_lines, context_lines, max_matches, byte offsets, or include_output: false."
                .to_string(),
        );
    }
    if req.options.digest == Some(true)
        && (req.options.verify_compact.unwrap_or_default().applies(true)
            || req.options.filter_regex.is_some()
            || req.options.tail_bytes.is_some()
            || req.options.tail_lines.is_some()
            || req.options.context_lines.is_some()
            || req.options.max_matches.is_some()
            || req.offset_bytes.is_some()
            || req.stderr_offset_bytes.is_some()
            || req.include_output == Some(false))
    {
        return Err(
            "digest cannot be combined with verify_compact, filter_regex, tail_bytes, tail_lines, context_lines, max_matches, byte offsets, or include_output: false."
                .to_string(),
        );
    }

    if req.wait_for_output && (readiness || req.options.tail_lines.is_some()) {
        return Err("wait_for_output cannot be combined with ready or tail_lines.".to_string());
    }
    if req.log_id.is_some()
        && (req.job_id.is_some() || readiness || req.wait_ms.is_some() || req.wait_for_output)
    {
        return Err(
            "A foreground log supports immediate reads only. Use log_read with log_id.".to_string(),
        );
    }

    let include_output = req.include_output.unwrap_or(
        !readiness
            || req.wait_for_output
            || req.offset_bytes.is_some()
            || req.stderr_offset_bytes.is_some(),
    );
    let searched = if text_wait && has_abort {
        StreamSelection::Both
    } else {
        req.ready
            .as_ref()
            .and_then(|r| r.stream)
            .unwrap_or(StreamSelection::Both)
    };
    let output_stream = req.stream.unwrap_or(StreamSelection::Both);

    for (stream_name, offset) in [
        ("stdout", req.offset_bytes),
        ("stderr", req.stderr_offset_bytes),
    ] {
        if offset.is_none() || (!search && !include_output && !req.wait_for_output) {
            continue;
        }
        if search && searched.includes_name(stream_name) {
            continue;
        }
        if (include_output || req.wait_for_output) && output_stream.includes_name(stream_name) {
            continue;
        }
        let key = if stream_name == "stdout" {
            "offset_bytes"
        } else {
            "stderr_offset_bytes"
        };
        return Err(format!(
            "{key} must refer to a selected stream ({stream_name})."
        ));
    }

    let filter_pattern = if req.include_output == Some(false) {
        None
    } else {
        if include_output
            && req.options.tail_lines.is_some()
            && (req.offset_bytes.is_some() || req.stderr_offset_bytes.is_some())
        {
            return Err("tail_lines cannot be combined with byte offsets.".to_string());
        }
        match req.options.filter_regex.as_ref() {
            Some(pat) => Some(compile_log_pattern(
                pat,
                !req.options.case_sensitive.unwrap_or(true),
            )?),
            None => None,
        }
    };

    let target = if let Some(ref log_id) = req.log_id {
        match registry.get_log(log_id) {
            Some(log) => ReadTarget::Log(log),
            None => ReadTarget::Missing,
        }
    } else if let Some(ref job_id) = req.job_id {
        match registry.get_job(job_id) {
            Some(job) => ReadTarget::Job(job),
            None => ReadTarget::Missing,
        }
    } else {
        ReadTarget::Missing
    };

    if target.merge_stderr() {
        if req.stream == Some(StreamSelection::Stderr) {
            return Err(
                "stderr is merged into stdout. Use stream \"stdout\" or \"both\".".to_string(),
            );
        }
        if req.stderr_offset_bytes.is_some() {
            return Err(
                "stderr is merged into stdout. Use offset_bytes instead of stderr_offset_bytes."
                    .to_string(),
            );
        }
        if let Some(ref ready) = req.ready {
            validate_merged_readiness(ready)?;
        }
    }

    Ok(PreparedRead::new(target, ready_pattern, filter_pattern))
}

/// Validate and execute a `log_read` or `job_wait` request.
#[cfg(test)]
pub(crate) async fn read_job(
    req: &ReadJobRequest,
    registry: &JobRegistry,
    cancel: CancellationToken,
    heartbeat: Option<&dyn Heartbeat>,
    compact_screen_budget: Option<usize>,
) -> Result<Value, String> {
    read_job_with_compactor(
        req,
        registry,
        cancel,
        heartbeat,
        compact_screen_budget,
        None,
    )
    .await
}

/// Validate and execute a `log_read` or `job_wait` request with an optional `BuildOutputCompactor`.
#[cfg(test)]
pub(crate) async fn read_job_with_compactor(
    req: &ReadJobRequest,
    registry: &JobRegistry,
    cancel: CancellationToken,
    heartbeat: Option<&dyn Heartbeat>,
    compact_screen_budget: Option<usize>,
    compactor: Option<&dyn BuildOutputCompactor>,
) -> Result<Value, String> {
    let prepared = prepare_read(req, registry)?;
    Ok(read_prepared_job(
        req,
        registry,
        prepared,
        cancel,
        heartbeat,
        compact_screen_budget,
        compactor,
    )
    .await)
}

/// Execute an already-validated [`PreparedRead`] request.
pub async fn read_prepared_job(
    req: &ReadJobRequest,
    registry: &JobRegistry,
    prepared: PreparedRead,
    cancel: CancellationToken,
    heartbeat: Option<&dyn Heartbeat>,
    compact_screen_budget: Option<usize>,
    compactor: Option<&dyn BuildOutputCompactor>,
) -> Value {
    if prepared.leases.is_none() && !matches!(prepared.target, ReadTarget::Missing) {
        // History eviction can retain a job for controlling its live descendants.
        // Resolve it again to distinguish that state from a concurrent discard.
        if let ReadTarget::Job(job) = &prepared.target
            && registry
                .get_job(&job.job_id)
                .is_some_and(|current| Arc::ptr_eq(&current, job))
            && job.is_evicted_control()
        {
            let (mut data, _) =
                super::service::job_metadata(job, req.include_command.unwrap_or(false));
            data.insert("output_evicted".into(), json!(true));
            data.insert(
                "retained_descendants".into(),
                json!(job.has_retained_descendants()),
            );
            data.insert("complete".into(), json!(false));
            if req.ready.is_some() || req.wait_for_output {
                data.insert("wait_reason".into(), json!("exited"));
            }
            return Value::Object(data);
        }
        return missing_handle_payload(req, registry);
    }
    if req.failure_context {
        return super::failure_context::read(&prepared.target, compactor, compact_screen_budget)
            .await
            .unwrap_or_else(|| missing_handle_payload(req, registry));
    }
    let phase = if req.ready.is_some() {
        "waiting_ready"
    } else {
        "running"
    };

    let log_read = registry.limits().reachable_exits.log_read;
    let add_cursor = log_read && req.ready.is_none() && req.include_output != Some(false);
    let compact_screen_budget = compact_screen_budget.map(|bytes| {
        if !add_cursor {
            return bytes;
        }
        let reserve = 230 + json!(req.options).to_string().len();
        bytes.saturating_sub(reserve.min(bytes / 2))
    });
    let has_compactor = compactor.is_some();
    let mut body = match &prepared.target {
        ReadTarget::Missing => ReadBody::missing(missing_handle_payload(req, registry)),
        ReadTarget::Log(_) => {
            read_target_body(
                req,
                &prepared.target,
                &prepared,
                cancel,
                compact_screen_budget,
                has_compactor,
            )
            .await
        }
        ReadTarget::Job(job) => {
            let fut = read_target_body(
                req,
                &prepared.target,
                &prepared,
                cancel,
                compact_screen_budget,
                has_compactor,
            );
            with_heartbeat(fut, &job.handle, phase, heartbeat).await
        }
    };

    if !matches!(prepared.target, ReadTarget::Missing) {
        let used_compacted = crate::jobs::verify_compact::maybe_apply_summary(
            &prepared.target,
            req,
            &mut body,
            compact_screen_budget,
            compactor,
        );
        if !used_compacted {
            if body.raw_window_skipped {
                let page_tail_bytes = body.page_tail_bytes;
                populate_raw_window(
                    &prepared.target,
                    req,
                    &prepared,
                    &mut body,
                    page_tail_bytes,
                    compact_screen_budget,
                );
            }
            attach_job_read_hint(
                &prepared.target,
                req,
                &prepared,
                &mut body,
                compact_screen_budget,
            );
        }
        if !log_read && let Some(map) = body.payload.as_object_mut() {
            map.remove("read_hint");
        }
        if add_cursor {
            let page = super::read_pages::continuation(req, &prepared.target, &body);
            if let (Some(map), Value::Object(metadata)) = (body.payload.as_object_mut(), page) {
                map.extend(metadata);
            }
        }
    }

    body.payload
}

pub(super) struct ReadBody {
    pub(super) payload: Value,
    pub(super) resume: ReadResume,
    pub(super) render_opts: PayloadRenderOptions,
    pub(super) observation: Map<String, Value>,
    pub(super) pages_snapshot: Option<SelectedPagesSnapshot>,
    pub(super) page_tail_bytes: Option<usize>,
    pub(super) raw_window_skipped: bool,
}

impl ReadBody {
    fn missing(payload: Value) -> Self {
        Self {
            payload,
            resume: ReadResume::default(),
            render_opts: PayloadRenderOptions::default(),
            observation: Map::new(),
            pages_snapshot: None,
            page_tail_bytes: None,
            raw_window_skipped: false,
        }
    }
}

fn active_paging_streams(
    target: &ReadTarget,
    req: &ReadJobRequest,
    eff_offset: Option<u64>,
    eff_stderr_offset: Option<u64>,
) -> Vec<&'static str> {
    let Some((stdout, stderr)) = target.channels() else {
        return Vec::new();
    };
    let sel = req.stream.unwrap_or(StreamSelection::Both);
    let mut streams = Vec::with_capacity(2);
    if sel.includes_stdout() && eff_offset.unwrap_or(0) < stdout.readable_bytes() {
        streams.push("stdout");
    }
    if sel.includes_stderr()
        && !target.merge_stderr()
        && eff_stderr_offset.unwrap_or(0) < stderr.readable_bytes()
    {
        streams.push("stderr");
    }
    streams
}

fn populate_raw_window(
    target: &ReadTarget,
    req: &ReadJobRequest,
    prepared: &PreparedRead,
    body: &mut ReadBody,
    page_tail_bytes: Option<usize>,
    compact_screen_budget: Option<usize>,
) {
    let eff_offset = body.render_opts.offset_bytes;
    let eff_stderr_offset = body.render_opts.stderr_offset_bytes;
    let capture_snapshot = compact_screen_budget.is_some()
        && !body.render_opts.summary
        && req.compact != Some(false)
        && eff_offset.is_none()
        && eff_stderr_offset.is_none();
    let (pages, pages_snapshot) = if body.render_opts.summary {
        (None, None)
    } else {
        select_pages_with_snapshot(
            target,
            req,
            prepared.filter_pattern.as_ref(),
            (eff_offset, eff_stderr_offset),
            page_tail_bytes,
            body.render_opts.strip_ansi,
            capture_snapshot,
        )
    };

    let mut resume = ReadResume::default();
    if let Some(ref selected) = pages {
        if let Some(ref out) = selected.stdout {
            resume.stdout = out.clipped_line_start;
        }
        if let Some(ref err) = selected.stderr {
            resume.stderr = err.clipped_line_start;
        }
    }

    let mut map = build_target_payload(target, &body.render_opts, pages.as_ref());
    for (k, v) in &body.observation {
        map.insert(k.clone(), v.clone());
    }
    body.payload = Value::Object(map);
    body.resume = resume;
    body.pages_snapshot = pages_snapshot;
    body.raw_window_skipped = false;
}

async fn read_target_body(
    req: &ReadJobRequest,
    target: &ReadTarget,
    prepared: &PreparedRead,
    cancel: CancellationToken,
    compact_screen_budget: Option<usize>,
    has_compactor: bool,
) -> ReadBody {
    let readiness = req.ready.is_some();
    let include_output = req.include_output.unwrap_or(
        !readiness
            || req.wait_for_output
            || req.offset_bytes.is_some()
            || req.stderr_offset_bytes.is_some(),
    );
    let wait_ms = req
        .wait_ms
        .unwrap_or(DEFAULT_JOB_WAIT_MS)
        .min(MAX_JOB_WAIT_MS);
    let strip_ansi = req.options.effective_strip_ansi();

    let mut eff_offset = req.offset_bytes;
    let mut eff_stderr_offset = req.stderr_offset_bytes;
    if req.wait_for_output
        && let Some((stdout, stderr)) = target.channels()
    {
        if req.stream != Some(StreamSelection::Stderr) {
            eff_offset.get_or_insert_with(|| stdout.readable_bytes());
        }
        if req.stream != Some(StreamSelection::Stdout) && !target.merge_stderr() {
            eff_stderr_offset.get_or_insert_with(|| stderr.readable_bytes());
        }
    }

    let paging =
        req.wait_for_output || req.offset_bytes.is_some() || req.stderr_offset_bytes.is_some();
    let omit_command = req
        .compact
        .unwrap_or_else(|| crate::shared::settings::is_compact_default_enabled() || paging);
    let mut render_opts = PayloadRenderOptions {
        offset_bytes: eff_offset,
        stderr_offset_bytes: eff_stderr_offset,
        tail_bytes: Some(
            req.options
                .tail_bytes
                .unwrap_or_else(configured_preview_bytes),
        ),
        stream: req.stream,
        include_command: req.include_command.unwrap_or(!readiness && !omit_command),
        summary: !include_output,
        strip_ansi,
        encoding: req.options.encoding,
        skip_spill_stat: false,
        skip_silence_probe: false,
    };

    let mut observation = Map::new();
    let mut page_tail_bytes = req.options.tail_bytes;

    if let ReadTarget::Job(job) = target {
        if let Some(ref ready) = req.ready {
            let obs = observe_readiness(
                job,
                ready,
                prepared.ready_pattern.as_ref(),
                &WaitOptions {
                    offset_bytes: eff_offset,
                    stderr_offset_bytes: eff_stderr_offset,
                    strip_ansi,
                    wait_ms,
                },
                cancel.clone(),
            )
            .await;
            let is_early_failure =
                obs.get("wait_reason")
                    .and_then(Value::as_str)
                    .is_some_and(|r| {
                        matches!(
                            r,
                            "exited"
                                | "aborted_on_text"
                                | "aborted_on_error"
                                | "timeout"
                                | "log_truncated"
                        )
                    });
            observation = obs;
            if is_early_failure && req.include_output.is_none() {
                let diag_cap = compact_screen_budget.unwrap_or(COMPACT_SCREEN_BYTES);
                let diag_tail = req.options.tail_bytes.unwrap_or(diag_cap).min(diag_cap);
                render_opts.summary = false;
                render_opts.tail_bytes = Some(diag_tail);
                if req.offset_bytes.is_none() && req.stderr_offset_bytes.is_none() {
                    render_opts.offset_bytes = None;
                    render_opts.stderr_offset_bytes = None;
                    eff_offset = None;
                    eff_stderr_offset = None;
                }
                page_tail_bytes = Some(diag_tail);
            }
        } else if req.wait_for_output {
            let reason =
                wait_for_new_output(job, eff_offset, eff_stderr_offset, wait_ms, &cancel).await;
            observation.insert("wait_reason".to_string(), json!(reason));
        } else if req.wait_ms.is_some() && job.is_running() {
            wait_for_job_event(job, wait_ms, &cancel, false).await;
        }
    }

    if paging
        && !render_opts.summary
        && req.options.tail_bytes.is_none()
        && req.compact != Some(false)
        && let Some(budget) = compact_screen_budget
    {
        let active_streams = active_paging_streams(target, req, eff_offset, eff_stderr_offset);
        if !active_streams.is_empty() {
            let page_bytes = suggested_log_page_bytes_with_encoding(
                target,
                &active_streams,
                budget,
                req.options.encoding,
            );
            render_opts.tail_bytes = Some(page_bytes);
            page_tail_bytes = Some(page_bytes);
        }
    }

    if crate::jobs::verify_compact::will_attempt_summary(
        target,
        req,
        render_opts.summary,
        has_compactor,
    ) {
        let skeleton_opts = PayloadRenderOptions {
            summary: true,
            ..render_opts.clone()
        };
        let mut map = build_target_payload(target, &skeleton_opts, None);
        for (k, v) in &observation {
            map.insert(k.clone(), v.clone());
        }
        return ReadBody {
            payload: Value::Object(map),
            resume: ReadResume::default(),
            render_opts,
            observation,
            pages_snapshot: None,
            page_tail_bytes,
            raw_window_skipped: true,
        };
    }

    let mut body = ReadBody {
        payload: Value::Null,
        resume: ReadResume::default(),
        render_opts,
        observation,
        pages_snapshot: None,
        page_tail_bytes,
        raw_window_skipped: false,
    };
    populate_raw_window(
        target,
        req,
        prepared,
        &mut body,
        page_tail_bytes,
        compact_screen_budget,
    );
    body
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
