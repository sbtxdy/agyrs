//! Session-local continuations. Only a digest of the original request and bounded
//! settlement metadata survive. All new launches still go through normal admission.
use super::{
    BatchRequest, BatchSlot, DagNodeOutput, DagScheduler, ExecutionService, PreparedBatchItem,
};
use crate::jobs::JobRecord;
use crate::output::capture_verify_preview;
use crate::session::batch_dag::{DagTempDir, INPUT_WARNING_PREFIX};
use crate::shared::limits::{FAILURE_TAIL_BYTES, OUTPUT_CAP_BYTES};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;
use uuid::Uuid;

pub(super) struct Previous {
    pub(super) slots: Vec<Option<BatchSlot>>,
    pub(super) outputs: Vec<Option<Result<DagNodeOutput, String>>>,
}

struct SavedBatch {
    id: String,
    request: String,
    previous: Previous,
    spill: Option<Arc<Mutex<DagTempDir>>>,
}

#[derive(Default)]
pub(crate) struct PendingBatches(Mutex<VecDeque<SavedBatch>>);

fn identity(req: &BatchRequest) -> String {
    let mut key = json!(req);
    let map = key.as_object_mut().expect("batch request");
    // Keep the serialized order stable when a retry adds the first, optional key.
    map.shift_remove("resume_id");
    map.shift_remove("foreground_wait_ms");
    agyrs_core::rev::sha256_hex(key.to_string().as_bytes())
}

fn settled(slot: &BatchSlot) -> Option<BatchSlot> {
    if slot.value["status"] == "not_started" {
        return None;
    }
    let mut value = json!({"reused":true});
    for key in [
        "index",
        "id",
        "name",
        "audit_id",
        "job_id",
        "prior_job_id",
        "status",
        "exit_code",
        "error_code",
        "timed_out",
        "killed_by",
        "kill_failed",
    ] {
        if let Some(field) = slot.value.get(key) {
            value[key] = field.clone();
        }
    }
    if let Some(warning) = slot.value["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|text| text.starts_with(INPUT_WARNING_PREFIX))
    {
        value["warnings"] = json!([warning]);
    }
    if super::is_batch_failure(&slot.value, slot.clean_success)
        && let Some(diagnostic) = super::summarize_failure_row(&slot.value).diagnostic
    {
        value["verify_summary"] = json!(diagnostic);
    }
    Some(BatchSlot {
        value,
        clean_success: slot.clean_success,
    })
}

/// Save diagnostics before screen fitting can trim the original streams.
pub(super) fn snapshot(slots: &[BatchSlot]) -> Option<Vec<Option<BatchSlot>>> {
    // A failed synchronous stop has no job to check on replay. Its tag cannot be released.
    if slots
        .iter()
        .any(|slot| slot.value["still_running"] == true && slot.value["job_id"].is_null())
    {
        return None;
    }
    let pending = slots.iter().any(|slot| {
        slot.value["status"] == "not_started"
            && matches!(
                slot.value["reason"].as_str(),
                Some("waiting_upstream" | "waiting_mutex" | "finalizer_pending" | "deadline")
            )
    });
    pending.then(|| slots.iter().map(settled).collect())
}

pub(super) fn check_log_ids(result: &mut Value, service: &ExecutionService, log_read: bool) {
    let expired = |row: &Value| {
        row["log_id"]
            .as_str()
            .is_some_and(|id| !log_read || service.jobs().get_log(id).is_none())
    };
    for key in ["results", "failure_summary"] {
        let Some(rows) = result.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        for row in rows {
            if expired(row) {
                let map = row.as_object_mut().expect("batch row");
                map.remove("log_id");
                map.remove("read_hint");
                map.remove("omitted");
            }
        }
    }
    if let Some(rows) = result
        .get_mut("success_log_summary")
        .and_then(Value::as_array_mut)
    {
        rows.retain(|row| !expired(row));
        if rows.is_empty() {
            result
                .as_object_mut()
                .expect("batch")
                .remove("success_log_summary");
        }
    }
}

fn handoff_diagnostic(job: &JobRecord) -> Option<String> {
    let stdout = job.handle.stdout();
    let stderr = job.handle.stderr();
    let _stdout_lease = stdout.lease_spill()?;
    let _stderr_lease = stderr.lease_spill()?;
    // Use the channels' original encodings and the same bounded head/tail decoder as verify.
    let limits = (OUTPUT_CAP_BYTES, FAILURE_TAIL_BYTES);
    let mut output = json!({});
    if !job.handle.merge_stderr() {
        output["stderr"] = Value::String(capture_verify_preview(stderr, limits, None).0);
    }
    output["stdout"] = Value::String(capture_verify_preview(stdout, limits, None).0);
    super::summarize_failure_row(&output).diagnostic
}

impl PendingBatches {
    pub(super) fn save(
        &self,
        req: &BatchRequest,
        mut slots: Vec<Option<BatchSlot>>,
        results: &Value,
        dag: Option<&DagScheduler>,
    ) -> String {
        // Screen fitting can allocate log handles even for previously complete inline output.
        for (idx, slot) in slots.iter_mut().enumerate() {
            if let Some(slot) = slot
                && let Some(id) = results[idx]["log_id"].as_str()
            {
                slot.value["log_id"] = json!(id);
            }
        }
        let id = Uuid::new_v4().simple().to_string();
        let saved = SavedBatch {
            id: id.clone(),
            request: identity(req),
            previous: Previous {
                outputs: dag.map_or_else(|| vec![None; slots.len()], DagScheduler::resume_outputs),
                slots,
            },
            spill: dag.map(DagScheduler::spill_guard),
        };
        let mut batches = self.0.lock();
        batches.push_back(saved);
        if batches.len() > 8 {
            let expired = batches.pop_front();
            drop(batches);
            drop(expired);
        }
        id
    }

    pub(super) async fn take(
        &self,
        service: &ExecutionService,
        req: &BatchRequest,
        items: &[PreparedBatchItem],
        dag: Option<&mut DagScheduler>,
    ) -> Result<Option<Previous>, String> {
        let Some(id) = &req.resume_id else {
            return Ok(None);
        };
        let request = identity(req);
        let mut jobs = Vec::new();
        let saved = {
            let mut batches = self.0.lock();
            let index = batches.iter().position(|saved| &saved.id == id).ok_or(
                "Unknown, expired or already consumed resume_id. Use the original session.",
            )?;
            let saved = &batches[index];
            if saved.request != request {
                return Err("Batch arguments or workspace changed. Replay the original batch with resume_id in its original workspace.".into());
            }
            // Do not consume the token for an early retry. A missing job is not an exit.
            for (index, slot) in saved.previous.slots.iter().enumerate() {
                let Some(job_id) = slot.as_ref().and_then(|slot| slot.value["job_id"].as_str())
                else {
                    continue;
                };
                let job = service
                    .jobs()
                    .get_job(job_id)
                    .ok_or_else(|| format!("Unknown status for {job_id}. Cannot resume."))?;
                if job.exit_code().is_none() {
                    return Err(format!(
                        "Waiting for {job_id}. Retry with the same resume_id after exit."
                    ));
                }
                jobs.push((index, job));
            }
            batches.remove(index).expect("validated batch")
        };
        let mut previous = saved.previous;
        if let Some(scheduler) = dag {
            if let Some(spill) = saved.spill {
                scheduler.use_spill(spill);
            }
            for (idx, job) in &jobs {
                let state = job.state_snapshot();
                if let Some(capture) = scheduler.capture_for(*idx)
                    && !state.timed_out
                    && state.killed_by.is_none()
                    && !state.kill_failed
                {
                    let stdout = job.handle.stdout().clone();
                    let options = items[*idx].request.options.clone();
                    previous.outputs[*idx] = Some(
                        tokio::task::spawn_blocking(move || {
                            let _lease = stdout.lease_spill();
                            capture.capture(&stdout, &options)
                        })
                        .await
                        .unwrap_or_else(|err| Err(format!("DAG stdout capture failed: {err}"))),
                    );
                }
            }
        }
        for (idx, job) in jobs {
            let state = job.state_snapshot();
            let slot = previous.slots[idx].as_mut().expect("handed off slot");
            slot.clean_success = state.is_clean_success();
            slot.value
                .as_object_mut()
                .expect("batch row")
                .remove("job_id");
            slot.value["prior_job_id"] = Value::String(job.job_id.clone());
            slot.value["exit_code"] = json!(state.exit_code);
            slot.value["status"] = json!(state.status.as_str());
            if let Some(code) = state.error_code {
                slot.value["error_code"] = json!(code);
            }
            if state.kill_failed {
                slot.value["kill_failed"] = json!(true);
            }
            if state.timed_out {
                slot.value["timed_out"] = json!(true);
            }
            if state.killed_by.is_some() {
                slot.value["killed_by"] = json!(state.killed_by);
            }
            if !slot.clean_success {
                if super::can_read_logs(service)
                    && let Some(id) = job.failure_log_id(&state)
                {
                    slot.value["log_id"] = json!(id);
                }
                let diagnostic = tokio::task::spawn_blocking(move || handoff_diagnostic(&job))
                    .await
                    .unwrap_or_else(|err| {
                        let hint = format!("Failed to read job output: {err}");
                        super::summarize_failure_row(&json!({"hint": hint})).diagnostic
                    });
                if let Some(text) = diagnostic.or_else(|| {
                    super::summarize_failure_row(&json!({"hint": state.hint})).diagnostic
                }) {
                    slot.value["verify_summary"] = Value::String(text);
                }
            }
        }
        Ok(Some(previous))
    }
}
