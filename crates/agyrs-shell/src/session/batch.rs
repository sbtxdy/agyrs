//! Parallel `exec_batch` orchestration engine: upfront multi-item validation, shared
//! foreground budget, bounded worker pool, `fail_fast`, bounded compact summaries
//! and screen-fit log retention.

use crate::exec::{ExecOptions, Heartbeat, Runtime};
use crate::session::admission::elapsed_ms_since;
use crate::session::batch_fit::{BatchBudget, fit_batch_to_compact_screen};
use crate::session::foreground_result::DeferredScreenLog;
use crate::session::outcomes::{
    BatchFailureRow, BatchHandoffRow, BatchNotStartedItem, BatchNotStartedRow, BatchOutcome,
};
use crate::session::service::{BatchItemExecOpts, ExecuteRequest, ExecutionService};
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{
    FOREGROUND_MS, HEARTBEAT_MS, MAX_BATCH_COMMANDS, MAX_CONCURRENCY, OUTPUT_CAP_BYTES,
    QUEUE_FLOOR_MS,
};
use crate::shared::present::ShellWireBudget;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

mod deserialize;
mod pages;
mod prepare;
mod summary;
pub(super) use pages::BatchPages;
pub use prepare::prepare_batch_items;
#[cfg(test)]
pub(crate) use summary::summarize_failure_row;
#[cfg(test)]
use summary::{
    FAILURE_DIAG_JSON_BYTES, FAILURE_DIAG_UTF16, FAILURE_NAME_JSON_BYTES, summarize_failure,
};
use summary::{strip_passing_body, summarize_failure_row_with_diagnostic, tag_result};

/// Single command entry inside [`BatchRequest::commands`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchCommandItem {
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize::command",
        skip_serializing_if = "String::is_empty"
    )]
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    pub stdin: Option<String>,
    pub cwd: Option<String>,
    pub shell: Option<Runtime>,
    pub timeout_ms: Option<u64>,
    pub login: Option<bool>,
    pub options: Option<ExecOptions>,
}

/// Request payload for `exec_batch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRequest {
    #[serde(deserialize_with = "deserialize::commands")]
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

/// Pre-validated batch command with merged options, ready for independent execution.
#[derive(Debug, Clone)]
pub struct PreparedBatchItem {
    pub name: Option<String>,
    pub request: ExecuteRequest,
    pub filter: Option<Regex>,
}

fn can_read_logs(service: &ExecutionService) -> bool {
    service.effective_exits(false).log_read && service.jobs().limits().reachable_exits.log_read
}

fn is_batch_failure(result: &Value, clean_success: bool) -> bool {
    !clean_success
        && result.get("job_id").is_none_or(Value::is_null)
        && result.get("status").and_then(Value::as_str) != Some("not_started")
}

struct BatchItemIdentity<'a> {
    index: usize,
    id: Option<&'a str>,
    name: Option<&'a str>,
}

fn store_slot(shared: &BatchWorkerShared, idx: usize, value: Value, clean_success: bool) {
    shared.results.lock()[idx] = Some(BatchSlot {
        value,
        clean_success,
    });
}

#[derive(Clone)]
struct BatchSlot {
    value: Value,
    clean_success: bool,
}

struct BatchWorkerShared {
    svc: Arc<ExecutionService>,
    items: Arc<[PreparedBatchItem]>,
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
    wire_budget: Option<ShellWireBudget>,
    allow_roots: bool,
}

fn compute_skip_reason(
    shared: &BatchWorkerShared,
    fail_fast: bool,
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
    } else if shared
        .batch_deadline
        .saturating_duration_since(Instant::now())
        <= Duration::from_millis(QUEUE_FLOOR_MS)
    {
        Some((
            ErrorCode::BatchDeadline,
            "This item was not dispatched. It can be retried individually.",
        ))
    } else if fail_fast && shared.failed.load(Ordering::Acquire) {
        Some((
            ErrorCode::BatchFailFast,
            "An earlier item failed before this item was dispatched.",
        ))
    } else {
        None
    }
}

async fn dispatch_or_skip_item(shared: &BatchWorkerShared, idx: usize) {
    let item = &shared.items[idx];
    let ident = BatchItemIdentity {
        index: idx,
        id: None,
        name: item.name.as_deref(),
    };

    let fail_fast = shared.fail_fast;
    if let Some((error_code, hint)) = compute_skip_reason(shared, fail_fast) {
        let mut v = BatchNotStartedItem {
            index: idx,
            id: None,
            name: ident.name.map(str::to_string),
            status: "not_started",
            error_code,
            hint,
        }
        .into_value();
        v["reason"] = json!(if error_code == ErrorCode::BatchDeadline {
            "deadline"
        } else {
            "not_dispatched"
        });
        store_slot(shared, idx, v, false);
        return;
    }

    let res = shared
        .svc
        .execute_batch_item(
            &item.request,
            BatchItemExecOpts {
                filter: item.filter.clone(),
                batch_deadline: shared.batch_deadline,
                omit_passing_output: shared.omit_passing_output,
                // A page budget enables deferred retention even with item fitting disabled.
                compact_screen_budget: shared
                    .compact_screen_budget
                    .or((item.request.compact == Some(false)).then_some(OUTPUT_CAP_BYTES)),
                wire_budget: shared.wire_budget,
                allow_roots: shared.allow_roots,
                extra_env: Vec::new(),
                abort: fail_fast.then(|| shared.fail_fast_abort.clone()),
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
    if is_not_started && tagged["timed_out"] == true {
        tagged["reason"] = json!("deadline");
        store_slot(shared, idx, tagged, false);
        return;
    }

    if is_not_started {
        tagged["reason"] = json!("not_dispatched");
    } else {
        let cancel_or_shutdown = shared.cancel.is_cancelled()
            || shared.shutdown.is_cancelled()
            || matches!(
                tagged.get("error_code").and_then(Value::as_str),
                Some(c) if c == ErrorCode::ExecCancelled.as_str()
                    || c == ErrorCode::ServerClosed.as_str()
            );
        let aborted_by_fail_fast = fail_fast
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
}

async fn run_batch_worker(shared: Arc<BatchWorkerShared>) {
    loop {
        let idx = shared.cursor.fetch_add(1, Ordering::AcqRel);
        if idx >= shared.items.len() {
            break;
        }
        dispatch_or_skip_item(&shared, idx).await;
    }
}

/// Spawn `worker_count` independent Tokio worker tasks so batch items run across cores in parallel.
async fn run_workers_parallel(worker_count: usize, shared: Arc<BatchWorkerShared>) {
    let mut join_set = JoinSet::new();
    for _ in 0..worker_count {
        join_set.spawn(run_batch_worker(Arc::clone(&shared)));
    }
    while join_set.join_next().await.is_some() {}
}

/// Per-call runtime controls for [`run_batch_with_ctx`].
pub(crate) struct BatchRunCtx<'a> {
    pub(crate) cancel: CancellationToken,
    pub(crate) heartbeat: Option<&'a dyn Heartbeat>,
    pub(crate) compact_screen_budget: Option<usize>,
    pub(crate) wire_budget: Option<ShellWireBudget>,
    pub(crate) allow_roots: bool,
}

pub(crate) async fn run_batch_with_ctx(
    service: &Arc<ExecutionService>,
    req: &BatchRequest,
    items: &[PreparedBatchItem],
    ctx: BatchRunCtx<'_>,
) -> Result<Value, String> {
    let BatchRunCtx {
        cancel,
        heartbeat,
        compact_screen_budget,
        wire_budget,
        allow_roots,
    } = ctx;
    let mut items: Arc<[PreparedBatchItem]> = Arc::from(items);
    let log_read = can_read_logs(service);
    if compact_screen_budget.is_none() && log_read && (wire_budget.is_some() || items.len() > 1) {
        // Structured replies have no screen limit. Keep raw channels available for a
        // possible continuation without fitting the item or changing summary budgets.
        for item in Arc::make_mut(&mut items) {
            let options = &item.request.options;
            let verify = options.verify_compact.unwrap_or_default().applies(true)
                && service.output_compactor.is_some();
            if !verify && options.digest != Some(true) {
                item.request.compact = Some(false);
            }
        }
    }
    // `exec_batch` is intentionally a collection of independent commands.  The former
    // dependency scheduler and resume token were retired in v6.  Keep the worker path
    // explicit here so a stale in-memory request cannot accidentally re-enable DAG mode.
    let started = Instant::now();
    let effective_budget_ms = req.foreground_wait_ms.unwrap_or(FOREGROUND_MS);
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
        items,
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
        wire_budget,
        allow_roots,
    });

    let workers_fut = run_workers_parallel(worker_count, Arc::clone(&shared));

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

    // There is no continuation token for independent batches.  A command that is handed off
    // remains an ordinary job and can be inspected with `job_wait`/`log_read`.
    let mut deferred_entries: Vec<_> = deferred_logs.lock().drain().collect();
    deferred_entries.sort_by_key(|(idx, _)| *idx);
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
            let diagnostics = deferred_entries
                .iter()
                .find(|(index, _)| *index == idx)
                .map(|(_, retainer)| &retainer.diagnostics);
            failure_summary.push(summarize_failure_row_with_diagnostic(&res, diagnostics));
        }
        results.push(res);
    }
    // Hidden diagnostics still inform the summary when logs cannot be replayed.
    if !log_read {
        deferred_entries.clear();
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

    let limits = compact_screen_budget
        .map(|screen| {
            let inline = wire_budget.map_or_else(
                || service.host_profile().inline_max_bytes,
                |wire| wire.max_wire_bytes,
            );
            BatchBudget::new(screen, inline)
        })
        .or_else(|| wire_budget.map(BatchBudget::for_wire));
    let mut result = if let Some(limits) = limits {
        fit_batch_to_compact_screen(
            &mut outcome,
            &deferred_entries,
            service.jobs(),
            omit_passing_output,
            limits,
            &shared.items,
        )
    } else {
        outcome.into_value()
    };
    if let Some(limits) = limits {
        result = service.batch_pages.first(result, limits);
    }
    Ok(result)
}

#[cfg(test)]
#[path = "batch_tests.rs"]
mod tests;
