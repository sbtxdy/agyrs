//! Parallel `exec_batch` orchestration engine: upfront multi-item validation, shared
//! foreground budget, bounded worker pool, `fail_fast`, bounded compact summaries
//! (1024..=9800 B, plugin default 9216 B), and screen-fit log retention.

use crate::exec::{ExecOptions, Heartbeat, Runtime};
use crate::output::strip_ansi;
use crate::session::admission::elapsed_ms_since;
use crate::session::batch_dag::{DagOutcome, DagScheduler, validate_dag_graph};
use crate::session::batch_fit::fit_batch_to_compact_screen;
use crate::session::foreground_result::DeferredScreenLog;
use crate::session::outcomes::{
    BatchFailureRow, BatchHandoffRow, BatchNotStartedItem, BatchNotStartedRow, BatchOutcome,
    ExecOutcome,
};
use crate::session::service::{
    BatchItemExecOpts, ExecuteRequest, ExecutionService, validate_execute_request_with_cache,
};
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{
    FOREGROUND_MS, HEARTBEAT_MS, MAX_BATCH_COMMANDS, MAX_CONCURRENCY, MAX_TIMEOUT_MS,
    MIN_TIMEOUT_MS, QUEUE_FLOOR_MS,
};
use crate::shared::preview::{clip_json_utf8_bytes, clip_utf16};
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const MAX_ITEM_NAME_UTF16: usize = 64;
const FAILURE_NAME_JSON_BYTES: usize = 192;
const FAILURE_DIAG_UTF16: usize = 120;
const FAILURE_DIAG_JSON_BYTES: usize = 128;

/// Single command entry inside [`BatchRequest::commands`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchCommandItem {
    #[serde(default)]
    pub id: Option<String>,
    pub name: Option<String>,
    pub command: String,
    pub stdin: Option<String>,
    pub cwd: Option<String>,
    pub shell: Option<Runtime>,
    pub timeout_ms: Option<u64>,
    pub login: Option<bool>,
    pub options: Option<ExecOptions>,
    #[serde(default)]
    pub after: Option<Vec<String>>,
    #[serde(default)]
    pub after_any: Option<Vec<String>>,
}

/// Request payload for `exec_batch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRequest {
    pub commands: Vec<BatchCommandItem>,
    pub concurrency: Option<usize>,
    pub foreground_wait_ms: Option<u64>,
    pub fail_fast: Option<bool>,
    pub omit_passing_output: Option<bool>,
    pub cwd: Option<String>,
    pub shell: Option<Runtime>,
    pub timeout_ms: Option<u64>,
    pub login: Option<bool>,
    pub options: Option<ExecOptions>,
}

/// Pre-validated, field-merged batch command ready for parallel or DAG dispatch.
#[derive(Debug, Clone)]
pub struct PreparedBatchItem {
    pub index: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub request: ExecuteRequest,
    pub filter: Option<Regex>,
    pub(crate) after: Vec<usize>,
    pub(crate) after_any: Vec<usize>,
    pub(crate) has_dependents: bool,
}

/// Validate batch-level settings and every command item BEFORE dispatching the first item.
///
/// Batch-level errors report the top-level field name; per-item validation errors are
/// prefixed with `commands[<0-based index>]: `.
pub fn prepare_batch_items(req: &BatchRequest) -> Result<Vec<PreparedBatchItem>, String> {
    if req.commands.is_empty() || req.commands.len() > MAX_BATCH_COMMANDS {
        return Err(format!(
            "commands must contain between 1 and {MAX_BATCH_COMMANDS} items."
        ));
    }
    if let Some(c) = req.concurrency
        && (c == 0 || c > MAX_CONCURRENCY)
    {
        return Err(format!(
            "concurrency must be between 1 and {MAX_CONCURRENCY}."
        ));
    }
    if let Some(fms) = req.foreground_wait_ms
        && (fms <= QUEUE_FLOOR_MS || fms > FOREGROUND_MS)
    {
        return Err(format!(
            "foreground_wait_ms must be between {} and {FOREGROUND_MS}.",
            QUEUE_FLOOR_MS + 1
        ));
    }
    if let Some(tms) = req.timeout_ms
        && !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&tms)
    {
        return Err(format!(
            "timeout_ms must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}."
        ));
    }
    if let Some(ref shared_opts) = req.options {
        shared_opts.validate_bounds_only()?;
    }
    let dag = validate_dag_graph(&req.commands)?;

    let mut filter_cache: HashMap<(String, bool), Regex> = HashMap::new();
    let mut prepared = Vec::with_capacity(req.commands.len());

    for (index, item) in req.commands.iter().enumerate() {
        if let Some(ref name) = item.name {
            let len = name.encode_utf16().count();
            if name.is_empty() || len > MAX_ITEM_NAME_UTF16 {
                return Err(format!(
                    "commands[{index}]: name must be 1 to {MAX_ITEM_NAME_UTF16} characters."
                ));
            }
        }
        let effective = ExecuteRequest {
            command: item.command.clone(),
            shell: item.shell.or(req.shell).unwrap_or(Runtime::Bash),
            cwd: item.cwd.clone().or_else(|| req.cwd.clone()),
            stdin: item.stdin.clone(),
            login: item.login.or(req.login).unwrap_or(false),
            timeout_ms: item.timeout_ms.or(req.timeout_ms),
            foreground_wait_ms: None,
            options: item.options.as_ref().map_or_else(
                || req.options.clone().unwrap_or_default(),
                |options| options.with_defaults(req.options.as_ref()),
            ),
            run_in_background: false,
            ready: None,
            compact: None,
            one_shot: false,
        };
        let validated = validate_execute_request_with_cache(&effective, &mut filter_cache)
            .map_err(|msg| format!("commands[{index}]: {msg}"))?;
        prepared.push(PreparedBatchItem {
            index,
            id: item.id.clone(),
            name: item.name.clone(),
            request: effective,
            filter: validated.filter,
            after: dag.after[index].clone(),
            after_any: dag.after_any[index].clone(),
            has_dependents: dag.has_dependents[index],
        });
    }

    Ok(prepared)
}

fn is_batch_failure(result: &Value, clean_success: bool) -> bool {
    !clean_success
        && result.get("job_id").is_none_or(Value::is_null)
        && result.get("status").and_then(Value::as_str) != Some("not_started")
}

fn sanitize_diagnostic_text(raw: &str) -> String {
    let stripped = strip_ansi(raw);
    let mut cleaned = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        let code = ch as u32;
        let is_ctrl = matches!(code, 0x00..=0x09 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F..=0x9F)
            || ch == '\u{2028}'
            || ch == '\u{2029}';
        cleaned.push(if is_ctrl { ' ' } else { ch });
    }
    cleaned.trim_end().to_string()
}

/// Build a bounded `failure_summary` row ensuring 16 rows fit comfortably inside a compact screen.
pub(crate) fn summarize_failure_row(result: &Value) -> BatchFailureRow {
    let index = result.get("index").and_then(Value::as_u64);
    let name = result
        .get("name")
        .or_else(|| result.get("id"))
        .and_then(Value::as_str)
        .map(|raw| clip_json_utf8_bytes(raw, FAILURE_NAME_JSON_BYTES).0);
    let (error_code, exit_code) = match result.get("error_code").and_then(Value::as_str) {
        Some(code) => (Some(code.to_string()), None),
        None => (None, result.get("exit_code").cloned()),
    };
    let log_id = result
        .get("log_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut fallback = None;
    let mut cause = None;
    for field in [
        "hint",
        "verify_summary",
        "digest",
        "stderr_tail",
        "stderr",
        "stdout_tail",
        "stdout",
    ] {
        let Some(raw) = result.get(field).and_then(Value::as_str) else {
            continue;
        };
        let cleaned = sanitize_diagnostic_text(raw);
        if cleaned.is_empty() {
            continue;
        }
        let mut lines = cleaned.split(['\n', '\r']).map(str::trim_start);
        if let Some(line) = lines
            .clone()
            .find(|line| crate::jobs::error_abort_regex().is_match(line))
        {
            cause = Some(line.to_owned());
            break;
        }
        if fallback.is_none() {
            fallback = lines.next_back().map(str::to_owned);
        }
    }
    let diagnostic = cause.or(fallback).map(|line| {
        let (clipped, _) = clip_utf16(&line, FAILURE_DIAG_UTF16);
        clip_json_utf8_bytes(&clipped, FAILURE_DIAG_JSON_BYTES).0
    });
    BatchFailureRow {
        index,
        name,
        error_code,
        exit_code,
        log_id,
        diagnostic,
    }
}

#[cfg(test)]
pub(crate) fn summarize_failure(result: &Value) -> Value {
    serde_json::to_value(summarize_failure_row(result)).expect("BatchFailureRow serialization")
}

struct BatchItemIdentity<'a> {
    index: usize,
    id: Option<&'a str>,
    name: Option<&'a str>,
}

fn init_tagged_map(ident: BatchItemIdentity<'_>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("index".to_string(), json!(ident.index));
    if let Some(id) = ident.id {
        out.insert("id".to_string(), json!(id));
    }
    if let Some(n) = ident.name {
        out.insert("name".to_string(), json!(n));
    }
    out
}

fn tag_result(ident: BatchItemIdentity<'_>, result: Value) -> Value {
    let mut out = init_tagged_map(ident);
    if let Value::Object(map) = result {
        for (k, v) in map {
            if k != "index" && k != "id" && k != "name" {
                out.insert(k, v);
            }
        }
    }
    Value::Object(out)
}

fn strip_passing_body(ident: BatchItemIdentity<'_>, result: &Value) -> Value {
    let mut out = init_tagged_map(ident);
    out.insert("exit_code".to_string(), json!(0));
    let was_truncated = result.get("truncated").and_then(Value::as_bool) == Some(true)
        || result.get("spill_truncated").and_then(Value::as_bool) == Some(true);
    if was_truncated && let Some(rh) = result.get("read_hint").filter(|v| !v.is_null()) {
        out.insert("read_hint".to_string(), rh.clone());
    }
    for key in ["audit_id", "log_id", "warnings", "spill_error"] {
        if let Some(val) = result.get(key).filter(|v| !v.is_null()) {
            out.insert(key.to_string(), val.clone());
        }
    }
    if result.get("spill_truncated").and_then(Value::as_bool) == Some(true) {
        out.insert("spill_truncated".to_string(), json!(true));
    }
    Value::Object(out)
}

fn store_slot(shared: &BatchWorkerShared, idx: usize, value: Value, clean_success: bool) {
    shared.results.lock()[idx] = Some(BatchSlot {
        value,
        clean_success,
    });
}

struct BatchSlot {
    value: Value,
    clean_success: bool,
}

struct BatchWorkerShared {
    svc: Arc<ExecutionService>,
    items: Arc<Vec<PreparedBatchItem>>,
    results: Arc<Mutex<Vec<Option<BatchSlot>>>>,
    deferred: Arc<Mutex<HashMap<usize, DeferredScreenLog>>>,
    cursor: Arc<AtomicUsize>,
    failed: Arc<AtomicBool>,
    fail_fast_abort: CancellationToken,
    cancel: CancellationToken,
    shutdown: CancellationToken,
    batch_deadline: Instant,
    fail_fast: bool,
    omit_passing_output: bool,
    compact_screen_budget: Option<usize>,
    allow_roots: bool,
}

fn compute_skip_reason(
    shared: &BatchWorkerShared,
    dep_skip: Option<(ErrorCode, &'static str)>,
) -> Option<(ErrorCode, &'static str)> {
    if shared.shutdown.is_cancelled() {
        Some((
            ErrorCode::ServerClosed,
            "The server session ended before this item was dispatched.",
        ))
    } else if shared.cancel.is_cancelled() {
        Some((
            ErrorCode::ExecCancelled,
            "This item was not dispatched. It can be retried individually.",
        ))
    } else if let Some(reason) = dep_skip {
        Some(reason)
    } else if shared
        .batch_deadline
        .saturating_duration_since(Instant::now())
        <= Duration::from_millis(QUEUE_FLOOR_MS)
    {
        Some((
            ErrorCode::BatchDeadline,
            "This item was not dispatched. It can be retried individually.",
        ))
    } else if shared.fail_fast && shared.failed.load(Ordering::Acquire) {
        Some((
            ErrorCode::BatchFailFast,
            "An earlier item failed before this item was dispatched.",
        ))
    } else {
        None
    }
}

async fn dispatch_or_skip_item(
    shared: &BatchWorkerShared,
    idx: usize,
    dep_skip: Option<(ErrorCode, &'static str)>,
    scheduler: Option<&DagScheduler>,
) -> (DagOutcome, Option<String>) {
    let item = &shared.items[idx];
    let ident = BatchItemIdentity {
        index: idx,
        id: item.id.as_deref(),
        name: item.name.as_deref(),
    };

    if let Some((error_code, hint)) = compute_skip_reason(shared, dep_skip) {
        let v = BatchNotStartedItem {
            index: idx,
            id: ident.id.map(str::to_string),
            name: ident.name.map(str::to_string),
            status: "not_started",
            error_code,
            hint,
        }
        .into_value();
        store_slot(shared, idx, v, false);
        return (DagOutcome::NotStarted, None);
    }

    let extra_env = match scheduler {
        Some(s) => match s.build_dep_env(idx) {
            Ok(env) => env,
            Err(err_msg) => {
                let err_val = tag_result(
                    ident,
                    ExecOutcome::failure(ErrorCode::ExecFailed, err_msg).into_value(),
                );
                shared.failed.store(true, Ordering::Release);
                store_slot(shared, idx, err_val, false);
                return (DagOutcome::Failed, None);
            }
        },
        None => Vec::new(),
    };
    let res = shared
        .svc
        .execute_batch_item(
            &item.request,
            BatchItemExecOpts {
                filter: item.filter.clone(),
                batch_deadline: shared.batch_deadline,
                omit_passing_output: shared.omit_passing_output,
                compact_screen_budget: shared.compact_screen_budget,
                allow_roots: shared.allow_roots,
                extra_env,
                capture_dag_stdout: item.has_dependents,
                abort: shared.fail_fast.then(|| shared.fail_fast_abort.clone()),
            },
            shared.cancel.clone(),
        )
        .await;

    let is_not_started = res.payload.get("status").and_then(Value::as_str) == Some("not_started");
    let mut tagged = if shared.omit_passing_output && res.clean_success {
        strip_passing_body(ident, &res.payload)
    } else {
        tag_result(ident, res.payload)
    };
    let dag_outcome = if is_not_started {
        DagOutcome::NotStarted
    } else if tagged.get("job_id").is_some_and(|v| !v.is_null()) {
        DagOutcome::HandedOff
    } else if res.clean_success {
        DagOutcome::Succeeded
    } else {
        DagOutcome::Failed
    };

    if !is_not_started {
        let cancel_or_shutdown = shared.cancel.is_cancelled()
            || shared.shutdown.is_cancelled()
            || matches!(
                tagged.get("error_code").and_then(Value::as_str),
                Some(c) if c == ErrorCode::ExecCancelled.as_str()
                    || c == ErrorCode::ServerClosed.as_str()
            );
        let aborted_by_fail_fast = shared.fail_fast
            && shared.fail_fast_abort.is_cancelled()
            && !cancel_or_shutdown
            && tagged.get("killed_by").and_then(Value::as_str) == Some("kill")
            && !res.clean_success;
        if aborted_by_fail_fast {
            if let Some(obj) = tagged.as_object_mut() {
                obj.insert("error_code".to_string(), json!(ErrorCode::BatchFailFast));
                obj.insert(
                    "hint".to_string(),
                    json!("Aborted in flight because an earlier item failed (fail_fast)."),
                );
            }
        } else if !cancel_or_shutdown && is_batch_failure(&tagged, res.clean_success) {
            shared.failed.store(true, Ordering::Release);
            if shared.fail_fast {
                shared.fail_fast_abort.cancel();
            }
        }
        if let Some(retainer) = res.deferred_log {
            shared.deferred.lock().insert(idx, retainer);
        }
    }
    store_slot(shared, idx, tagged, res.clean_success);
    (dag_outcome, res.dag_stdout)
}

async fn run_batch_worker(shared: Arc<BatchWorkerShared>) {
    loop {
        let idx = shared.cursor.fetch_add(1, Ordering::AcqRel);
        if idx >= shared.items.len() {
            break;
        }
        let _ = dispatch_or_skip_item(&shared, idx, None, None).await;
    }
}

async fn run_dag_worker(shared: Arc<BatchWorkerShared>, scheduler: Arc<DagScheduler>) {
    while let Some((idx, dep_skip)) = scheduler.pop_ready().await {
        let (outcome, dag_stdout) =
            dispatch_or_skip_item(&shared, idx, dep_skip, Some(&scheduler)).await;
        scheduler.finish_node(idx, outcome, dag_stdout);
    }
}

/// Spawn `worker_count` independent Tokio worker tasks so batch items run across cores in parallel.
async fn run_workers_parallel(worker_count: usize, shared: Arc<BatchWorkerShared>) {
    let has_dag = shared
        .items
        .iter()
        .any(|it| it.id.is_some() || !it.after.is_empty() || !it.after_any.is_empty());
    let mut join_set = JoinSet::new();
    if has_dag {
        let scheduler = Arc::new(DagScheduler::from_prepared(Arc::clone(&shared.items)));
        for _ in 0..worker_count {
            join_set.spawn(run_dag_worker(Arc::clone(&shared), Arc::clone(&scheduler)));
        }
        while join_set.join_next().await.is_some() {}
    } else {
        for _ in 0..worker_count {
            join_set.spawn(run_batch_worker(Arc::clone(&shared)));
        }
        while join_set.join_next().await.is_some() {}
    }
}

/// Per-call runtime controls for [`run_batch_with_ctx`].
pub(crate) struct BatchRunCtx<'a> {
    pub(crate) cancel: CancellationToken,
    pub(crate) heartbeat: Option<&'a dyn Heartbeat>,
    pub(crate) compact_screen_budget: Option<usize>,
    pub(crate) allow_roots: bool,
}

/// Dispatch pre-validated batch items in parallel within a single shared foreground budget.
pub async fn run_batch(
    service: &Arc<ExecutionService>,
    req: &BatchRequest,
    items: &[PreparedBatchItem],
    cancel: CancellationToken,
    heartbeat: Option<&dyn Heartbeat>,
    compact_screen_budget: Option<usize>,
) -> Value {
    run_batch_with_ctx(
        service,
        req,
        items,
        BatchRunCtx {
            cancel,
            heartbeat,
            compact_screen_budget,
            allow_roots: true,
        },
    )
    .await
}

pub(crate) async fn run_batch_with_ctx(
    service: &Arc<ExecutionService>,
    req: &BatchRequest,
    items: &[PreparedBatchItem],
    ctx: BatchRunCtx<'_>,
) -> Value {
    let BatchRunCtx {
        cancel,
        heartbeat,
        compact_screen_budget,
        allow_roots,
    } = ctx;
    let started = Instant::now();
    let effective_budget_ms = req
        .foreground_wait_ms
        .unwrap_or(FOREGROUND_MS)
        .min(FOREGROUND_MS);
    let batch_deadline = started + Duration::from_millis(effective_budget_ms);
    let worker_count = req
        .concurrency
        .unwrap_or(MAX_CONCURRENCY)
        .min(items.len())
        .max(1);
    let fail_fast = req.fail_fast.unwrap_or(false);
    let omit_passing_output = req.omit_passing_output.unwrap_or(false);

    let results_slot: Arc<Mutex<Vec<Option<BatchSlot>>>> =
        Arc::new(Mutex::new((0..items.len()).map(|_| None).collect()));
    let deferred_logs: Arc<Mutex<HashMap<usize, DeferredScreenLog>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let shared = Arc::new(BatchWorkerShared {
        svc: Arc::clone(service),
        items: Arc::new(items.to_vec()),
        results: Arc::clone(&results_slot),
        deferred: Arc::clone(&deferred_logs),
        cursor: Arc::new(AtomicUsize::new(0)),
        failed: Arc::new(AtomicBool::new(false)),
        fail_fast_abort: CancellationToken::new(),
        cancel,
        shutdown: service.shutdown_token(),
        batch_deadline,
        fail_fast,
        omit_passing_output,
        compact_screen_budget,
        allow_roots,
    });

    let workers_fut = run_workers_parallel(worker_count, shared);

    if let Some(hb) = heartbeat {
        tokio::pin!(workers_fut);
        let mut interval = tokio::time::interval(Duration::from_millis(HEARTBEAT_MS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                biased;
                () = &mut workers_fut => break,
                _ = interval.tick() => {
                    hb.beat("running", Some("waiting for batch results"));
                }
            }
        }
    } else {
        workers_fut.await;
    }

    let slots: Vec<BatchSlot> = {
        let mut guard = results_slot.lock();
        guard
            .drain(..)
            .map(|slot| slot.expect("every batch item slot must be populated"))
            .collect()
    };

    let mut handoffs: Vec<BatchHandoffRow> = Vec::new();
    let mut not_started: Vec<BatchNotStartedRow> = Vec::new();
    let mut failure_summary: Vec<BatchFailureRow> = Vec::new();
    let mut results = Vec::with_capacity(slots.len());

    for (idx, slot) in slots.into_iter().enumerate() {
        let (res, clean_success) = (slot.value, slot.clean_success);
        let row_idx = res
            .get("index")
            .and_then(Value::as_u64)
            .map_or(idx, |v| v as usize);
        if let Some(job_id) = res.get("job_id").and_then(Value::as_str) {
            handoffs.push(BatchHandoffRow {
                index: row_idx,
                job_id: job_id.to_string(),
            });
        } else if res.get("status").and_then(Value::as_str) == Some("not_started") {
            not_started.push(BatchNotStartedRow {
                index: row_idx,
                error_code: res
                    .get("error_code")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        } else if is_batch_failure(&res, clean_success) {
            failure_summary.push(summarize_failure_row(&res));
        }
        results.push(res);
    }
    failure_summary
        .sort_by_key(|row| row.error_code.as_deref() == Some(ErrorCode::BatchFailFast.as_str()));

    let total = results.len();
    let failed_count = failure_summary.len();
    let handed_off_count = handoffs.len();
    let not_started_count = not_started.len();
    let succeeded = total.saturating_sub(failed_count + handed_off_count + not_started_count);
    let ok = succeeded == total;

    let mut outcome = BatchOutcome {
        ok,
        total,
        succeeded,
        failed: failed_count,
        handed_off: handed_off_count,
        not_started: not_started_count,
        duration_ms: elapsed_ms_since(started),
        handoff_summary: handoffs,
        not_started_summary: not_started,
        failure_summary,
        success_log_summary: Vec::new(),
        results,
    };

    let mut deferred_entries: Vec<(usize, DeferredScreenLog)> = {
        let mut guard = deferred_logs.lock();
        guard.drain().collect()
    };
    deferred_entries.sort_by_key(|(idx, _)| *idx);

    if let Some(budget) = compact_screen_budget {
        return fit_batch_to_compact_screen(
            &mut outcome,
            &deferred_entries,
            service.jobs(),
            omit_passing_output,
            budget,
        );
    }

    outcome.into_value()
}

#[cfg(test)]
#[path = "batch_tests.rs"]
mod tests;
