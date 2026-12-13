//! Session-local continuations. Only a digest of the original request and bounded
//! settlement metadata survive. All new launches still go through normal admission.
use super::{
    BatchRequest, BatchSlot, DagNodeOutput, DagScheduler, ExecutionService, PreparedBatchItem,
};
use crate::session::batch_dag::DagTempDir;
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
        "log_id",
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
    Some(BatchSlot {
        value,
        clean_success: slot.clean_success,
    })
}

impl PendingBatches {
    pub(super) fn save(
        &self,
        req: &BatchRequest,
        slots: &[BatchSlot],
        dag: Option<&DagScheduler>,
    ) -> Option<String> {
        if !slots.iter().any(|slot| {
            slot.value["status"] == "not_started"
                && matches!(
                    slot.value["reason"].as_str(),
                    Some("waiting_upstream" | "finalizer_pending" | "deadline")
                )
        }) {
            return None;
        }
        let id = Uuid::new_v4().simple().to_string();
        let saved = SavedBatch {
            id: id.clone(),
            request: identity(req),
            previous: Previous {
                slots: slots.iter().map(settled).collect(),
                outputs: dag.map_or_else(|| vec![None; slots.len()], DagScheduler::resume_outputs),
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
        Some(id)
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
            slot.clean_success = state.exit_code == Some(0)
                && state.error_code.is_none()
                && !state.timed_out
                && state.killed_by.is_none()
                && !state.kill_failed;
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
        }
        Ok(Some(previous))
    }
}
