use super::JobRegistry;
use crate::exec::Heartbeat;
use crate::shared::limits::HEARTBEAT_MS;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Subscribe once per known job under a common deadline. Dropping the remaining
/// subscribers after `any` or cancellation has no effect on the processes.
pub(crate) async fn wait_many(
    registry: &JobRegistry,
    ids: Vec<String>,
    mode: &str,
    wait_ms: u64,
    cancel: CancellationToken,
    heartbeat: Option<&dyn Heartbeat>,
) -> Value {
    let jobs: Vec<_> = ids.iter().map(|id| registry.get_job(id)).collect();
    let mut pending = JoinSet::new();
    let mut exited = false;
    for job in jobs.iter().flatten() {
        if job.is_running() {
            let job = std::sync::Arc::clone(job);
            pending.spawn(async move { job.wait_finished().await });
        } else if job.exit_code().is_some() {
            exited = true;
        }
    }
    let deadline = tokio::time::sleep(Duration::from_millis(wait_ms));
    tokio::pin!(deadline);
    let mut beat = tokio::time::interval(Duration::from_millis(HEARTBEAT_MS));
    beat.tick().await;
    let mut reason = "settled";
    while !pending.is_empty() && !(mode == "any" && exited) {
        tokio::select! {
            _ = cancel.cancelled() => { reason = "cancelled"; break; }
            _ = &mut deadline => { reason = "timeout"; break; }
            _ = beat.tick(), if heartbeat.is_some() => {
                if let Some(hb) = heartbeat { hb.beat("running", Some("waiting for jobs")); }
            }
            _ = pending.join_next() => { exited = jobs.iter().flatten().any(|job| job.exit_code().is_some()); }
        }
    }
    let mut count = 0;
    let rows: Vec<_> = ids.iter().zip(jobs).map(|(id, job)| {
        let Some(job) = job else {
            return json!({"job_id":id,"status_known":false,"error_code":"JOB_NOT_FOUND"});
        };
        let state = job.state_snapshot();
        count += usize::from(state.exit_code.is_some());
        let mut row = json!({"job_id":id,"status_known":true,"status":state.status.as_str(),"exit_code":state.exit_code});
        if let Some(receipt) = job.verification.get() { row["verify_record"] = receipt.clone(); }
        row
    }).collect();
    let complete = count == ids.len();
    let condition_met = complete || (mode == "any" && count > 0);
    if condition_met {
        reason = "exited";
    } else if reason == "settled" {
        reason = "unknown";
    }
    json!({"mode":mode,"condition_met":condition_met,"complete":complete,"wait_reason":reason,"exited":count,"jobs":rows})
}
