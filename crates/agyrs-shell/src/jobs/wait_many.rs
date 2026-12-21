use super::JobRegistry;
use crate::exec::Heartbeat;
use crate::shared::limits::HEARTBEAT_MS;
use crate::shared::present::ShellWireBudget;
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
    wire: ShellWireBudget,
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
    let result = json!({"mode":mode,"condition_met":condition_met,"complete":complete,"wait_reason":reason,"exited":count,"jobs":rows});
    fit_outcomes(result, wire.without_structured())
}

fn fit_outcomes(mut result: Value, wire: ShellWireBudget) -> Value {
    if wire.fits(&result, false) {
        return result;
    }
    // IDs are already known to this caller. Never drop a row or count a missing job as an exit.
    result["by_input_order"] = json!(true);
    for row in result["jobs"].as_array_mut().expect("wait outcomes") {
        row.as_object_mut().expect("wait outcome").remove("job_id");
    }
    if wire.fits(&result, false) {
        return result;
    }
    for row in result["jobs"].as_array_mut().expect("wait outcomes") {
        row.as_object_mut()
            .expect("wait outcome")
            .retain(|key, value| {
                matches!(key.as_str(), "status" | "exit_code")
                    || (key == "status_known" && value == false)
            });
    }
    if !wire.fits(&result, false) {
        // Sixteen full-width Windows exit codes can exhaust a 1 KiB frame.
        let statuses: Vec<_> = result["jobs"]
            .as_array_mut()
            .expect("wait outcomes")
            .iter_mut()
            .map(|row| row.as_object_mut().expect("wait outcome").remove("status"))
            .collect();
        result["statuses"] = json!(statuses);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::limits::MAX_BATCH_COMMANDS;

    #[test]
    fn largest_wait_keeps_full_width_exit_codes_and_status_at_one_kib() {
        let wire = ShellWireBudget::new(1024, false, false);
        let jobs: Vec<_> = (0..MAX_BATCH_COMMANDS)
            .map(|i| {
                json!({"job_id": format!("job-{i:019}"), "status_known":true,
                "status":"exited", "exit_code":i32::MIN + i as i32})
            })
            .collect();
        let result = fit_outcomes(
            json!({"mode":"all","condition_met":true,
            "complete":true,"wait_reason":"exited","exited":jobs.len(),"jobs":jobs}),
            wire,
        );
        assert!(wire.fits(&result, false));
        assert_eq!(result["by_input_order"], true);
        for (index, expected) in jobs.iter().enumerate() {
            assert_eq!(result["jobs"][index]["exit_code"], expected["exit_code"]);
            assert_eq!(result["statuses"][index], expected["status"]);
        }
    }
}
