//! Parallel `exec_batch` orchestration engine: upfront multi-item validation, shared
//! foreground budget, bounded worker pool, `fail_fast`, bounded compact summaries
//! and screen-fit log retention.

use crate::exec::{ExecOptions, Heartbeat, Runtime};
use crate::session::admission::elapsed_ms_since;
use crate::session::batch_dag::{
    DagNodeOutput, DagOutcome, DagScheduler, DagSkip, InputRefs, append_warning,
    build_node_dep_env, settle_dag_node_outcome,
};
use crate::session::batch_fit::{BatchBudget, fit_batch_to_compact_screen};
use crate::session::foreground_result::DeferredScreenLog;
use crate::session::outcomes::{
    BatchFailureRow, BatchHandoffRow, BatchNotStartedItem, BatchNotStartedRow, BatchOutcome,
    ExecOutcome,
};
use crate::session::service::{BatchItemExecOpts, ExecuteRequest, ExecutionService};
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{
    FOREGROUND_MS, HEARTBEAT_MS, MAX_BATCH_COMMANDS, MAX_CONCURRENCY, OUTPUT_CAP_BYTES,
    QUEUE_FLOOR_MS,
};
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
mod resume;
mod summary;
pub(super) use pages::BatchPages;
pub use prepare::prepare_batch_items;
pub(super) use resume::PendingBatches;
pub(crate) use summary::summarize_failure_row;
#[cfg(test)]
use summary::{
    FAILURE_DIAG_JSON_BYTES, FAILURE_DIAG_UTF16, FAILURE_NAME_JSON_BYTES, summarize_failure,
};
use summary::{strip_passing_body, tag_result};

/// Single command entry inside [`BatchRequest::commands`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchCommandItem {
    #[serde(default)]
    pub id: Option<String>,
    /// Case-insensitive exclusion tag, scoped to this batch and its continuations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mutex: Option<String>,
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
    /// Best-effort priority for this preview within the shared compact response budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserve_output_bytes: Option<usize>,
    #[serde(default)]
    pub raw_file: Option<bool>,
    #[serde(default)]
    pub after: Option<Vec<String>>,
    #[serde(default)]
    pub after_any: Option<Vec<String>>,
    pub inputs: Option<Vec<String>>,
    pub finally: Option<bool>,
}

/// Request payload for `exec_batch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<String>,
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

/// Pre-validated, field-merged batch command ready for parallel or DAG dispatch.
#[derive(Debug, Clone)]
pub struct PreparedBatchItem {
    pub id: Option<String>,
    pub name: Option<String>,
    pub(crate) mutex: Option<Arc<str>>,
    pub request: ExecuteRequest,
    pub(crate) reserve_output_bytes: Option<usize>,
    pub filter: Option<Regex>,
    pub(crate) after: Vec<usize>,
    pub(crate) after_any: Vec<usize>,
    pub(crate) inputs: Vec<usize>,
    pub(crate) input_refs: InputRefs,
    pub(crate) capture_stdout: bool,
    pub(crate) finally: bool,
    pub(crate) raw_file: bool,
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
    previous: Option<resume::Previous>,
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
    allow_roots: bool,
}

fn compute_skip_reason(
    shared: &BatchWorkerShared,
    dep_skip: Option<DagSkip>,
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
    } else if let Some(reason) = dep_skip {
        Some((ErrorCode::BatchDepFailed, reason.hint()))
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

async fn dispatch_or_skip_item(
    shared: &BatchWorkerShared,
    idx: usize,
    dep_skip: Option<DagSkip>,
    scheduler: Option<&Arc<DagScheduler>>,
) -> (DagOutcome, Option<Result<DagNodeOutput, String>>) {
    let item = &shared.items[idx];
    if let Some(previous) = &shared.previous
        && let Some(slot) = &previous.slots[idx]
    {
        let outcome = if slot.clean_success {
            DagOutcome::Succeeded
        } else {
            DagOutcome::Failed
        };
        store_slot(shared, idx, slot.value.clone(), slot.clean_success);
        return (outcome, previous.outputs[idx].clone());
    }
    let ident = BatchItemIdentity {
        index: idx,
        id: item.id.as_deref(),
        name: item.name.as_deref(),
    };

    let fail_fast = shared.fail_fast && !item.finally;
    if let Some((error_code, hint)) = compute_skip_reason(shared, dep_skip, fail_fast) {
        let mut v = BatchNotStartedItem {
            index: idx,
            id: ident.id.map(str::to_string),
            name: ident.name.map(str::to_string),
            status: "not_started",
            error_code,
            hint,
        }
        .into_value();
        let (reason, deferred) = match (error_code, dep_skip) {
            (ErrorCode::BatchDepFailed, Some(DagSkip::WaitingMutex)) => ("waiting_mutex", true),
            (ErrorCode::BatchDepFailed, Some(DagSkip::WaitingUpstream)) => {
                ("waiting_upstream", true)
            }
            (ErrorCode::BatchDepFailed, _) => ("dependency_failed", false),
            (ErrorCode::BatchDeadline, _) => ("deadline", true),
            _ => ("not_dispatched", false),
        };
        v["reason"] = json!(if item.finally && deferred {
            "finalizer_pending"
        } else {
            reason
        });
        store_slot(shared, idx, v, false);
        // Propagate an unsettled dependency through after_any as well as after.
        return (
            if deferred {
                DagOutcome::Deferred
            } else {
                DagOutcome::NotStarted
            },
            None,
        );
    }

    let extra_env = match build_node_dep_env(scheduler, idx).await {
        Ok(env) => env,
        Err(err_msg) => {
            let err_val = tag_result(
                ident,
                ExecOutcome::failure(ErrorCode::ExecFailed, err_msg).into_value(),
            );
            shared.failed.store(true, Ordering::Release);
            if shared.fail_fast {
                shared.fail_fast_abort.cancel();
            }
            store_slot(shared, idx, err_val, false);
            return (DagOutcome::Failed, None);
        }
    };
    let has_dep_env = !extra_env.is_empty();
    let warning = scheduler.and_then(|s| s.input_warning(idx, &extra_env));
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
                allow_roots: shared.allow_roots,
                extra_env,
                capture_dag_stdout: scheduler.and_then(|s| s.capture_for(idx)),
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
    if !is_not_started && let Some(warning) = warning {
        append_warning(&mut tagged, warning);
    }
    if is_not_started && tagged["timed_out"] == true {
        tagged["reason"] = json!(if item.finally {
            "finalizer_pending"
        } else {
            "deadline"
        });
        store_slot(shared, idx, tagged, false);
        return (DagOutcome::Deferred, None);
    }
    let dag_outcome = settle_dag_node_outcome(
        scheduler,
        shared.svc.jobs(),
        has_dep_env,
        is_not_started,
        res.clean_success,
        &tagged,
    );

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
async fn run_workers_parallel(
    worker_count: usize,
    shared: Arc<BatchWorkerShared>,
    dag: Option<Arc<DagScheduler>>,
) {
    let mut join_set = JoinSet::new();
    if let Some(scheduler) = dag {
        for _ in 0..worker_count {
            join_set.spawn(run_dag_worker(Arc::clone(&shared), Arc::clone(&scheduler)));
        }
    } else {
        for _ in 0..worker_count {
            join_set.spawn(run_batch_worker(Arc::clone(&shared)));
        }
    }
    while join_set.join_next().await.is_some() {}
}

/// Per-call runtime controls for [`run_batch_with_ctx`].
pub(crate) struct BatchRunCtx<'a> {
    pub(crate) cancel: CancellationToken,
    pub(crate) heartbeat: Option<&'a dyn Heartbeat>,
    pub(crate) compact_screen_budget: Option<usize>,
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
        allow_roots,
    } = ctx;
    let mut items: Arc<[PreparedBatchItem]> = Arc::from(items);
    let log_read = can_read_logs(service);
    if compact_screen_budget.is_none() && log_read && items.len() > 1 {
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
    let has_dag = items.iter().any(|it| {
        it.mutex.is_some() || it.id.is_some() || !it.after.is_empty() || !it.after_any.is_empty()
    });
    let mut dag = has_dag.then(|| DagScheduler::from_prepared(Arc::clone(&items)));
    let previous = service
        .pending_batches
        .take(service, req, &items, dag.as_mut())
        .await?;
    let dag = dag.map(Arc::new);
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
    let prior_failure = previous
        .as_ref()
        .is_some_and(|p| p.slots.iter().flatten().any(|slot| !slot.clean_success));
    let shared = Arc::new(BatchWorkerShared {
        previous,
        svc: Arc::clone(service),
        items,
        results: Arc::clone(&results_slot),
        deferred: Arc::clone(&deferred_logs),
        cursor: Arc::new(AtomicUsize::new(0)),
        failed: Arc::new(AtomicBool::new(prior_failure)),
        fail_fast_abort: CancellationToken::new(),
        cancel,
        shutdown: service.shutdown_token(),
        batch_deadline,
        fail_fast,
        omit_passing_output,
        compact_screen_budget,
        allow_roots,
    });

    let workers_fut = run_workers_parallel(worker_count, Arc::clone(&shared), dag.clone());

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

    let mut slots: Vec<BatchSlot> = {
        let mut guard = results_slot.lock();
        guard
            .drain(..)
            .map(|slot| slot.expect("every batch item slot must be populated"))
            .collect()
    };

    let snapshot = if shared.cancel.is_cancelled() || shared.shutdown.is_cancelled() {
        None
    } else {
        resume::snapshot(&slots)
    };
    let mut deferred_entries: Vec<_> = deferred_logs.lock().drain().collect();
    deferred_entries.sort_by_key(|(idx, _)| *idx);
    if !log_read {
        deferred_entries.clear();
    } else if snapshot.is_some() {
        // The continuation drops both streams. Keep logs for failures and priority items.
        for (idx, retainer) in &deferred_entries {
            let slot = &mut slots[*idx];
            if (is_batch_failure(&slot.value, slot.clean_success)
                || shared.items[*idx].reserve_output_bytes.is_some())
                && slot.value["log_id"].is_null()
            {
                retainer.retain_into(service.jobs(), &mut slot.value);
            }
        }
    }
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

    let limits = compact_screen_budget.map(|screen| {
        BatchBudget::new(
            screen,
            service.host_profile().inline_max_bytes,
            &shared.items,
        )
    });
    let mut result = if let Some(mut limits) = limits {
        if snapshot.is_some() {
            limits.screen = limits.screen.saturating_sub(64);
            limits.encoded = limits.encoded.map(|value| value.saturating_sub(64));
        }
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
    // Fitting the last item can evict an earlier log. Publish only handles still readable.
    resume::check_log_ids(&mut result, service, log_read);
    if let Some(slots) = snapshot {
        let id = service
            .pending_batches
            .save(req, slots, &result["results"], dag.as_deref());
        result["resume_id"] = json!(id);
    }
    if let Some(limits) = limits {
        result = service.batch_pages.first(result, limits);
    }
    Ok(result)
}

#[cfg(test)]
#[path = "batch_native_tests.rs"]
mod native_tests;

#[cfg(test)]
#[path = "batch_tests.rs"]
mod tests;
