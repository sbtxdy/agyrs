//! Single and batch process-tree termination (`job_kill`) with graceful settle waiting,
//! survivor descendant cleanup, optional handle discard, and ordered failure summaries.

use crate::exec::KillReason;
use crate::jobs::outcomes::{MissingHandleOutcome, to_json_map};
use crate::jobs::registry::{EXITED_KILL_FAILED_HINT, JobRegistry, JobStatus};
use crate::jobs::service::{PayloadRenderOptions, job_payload_with_snapshot, unknown_job_hint};
use crate::shared::error_code::{ErrorCode, all_batch_items_rejected};
use crate::shared::limits::{KILL_SETTLE_WAIT_MS, MAX_GRACEFUL_MS};
use crate::shared::present::ShellWireBudget;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;

/// Single-job stop request for `job_kill`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopJobRequest {
    pub job_id: String,
    #[serde(default)]
    pub graceful_ms: u64,
    #[serde(default)]
    pub discard: bool,
    #[serde(default)]
    pub include_command: Option<bool>,
}

/// Batch stop request for `job_kill { job_ids }`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopJobsRequest {
    pub job_ids: Vec<String>,
    #[serde(default)]
    pub graceful_ms: u64,
    #[serde(default)]
    pub discard: bool,
    #[serde(default)]
    pub include_command: Option<bool>,
}

struct StopSummary {
    payload: Map<String, Value>,
    error_code: Option<String>,
    still_running: bool,
    kill_failed: bool,
}

impl StopSummary {
    fn from_snapshot(
        payload: Map<String, Value>,
        snap: &crate::jobs::registry::JobStateSnapshot,
        kill_failed: bool,
    ) -> Self {
        Self {
            payload,
            error_code: snap.error_code.map(|c| c.as_str().to_string()),
            still_running: snap.status == JobStatus::Running,
            kill_failed,
        }
    }
}

async fn stop_and_summarize(
    registry: &JobRegistry,
    job_id: &str,
    graceful_ms: u64,
    include_command: Option<bool>,
) -> Option<StopSummary> {
    let job = registry.get_job(job_id)?;
    let render_opts = PayloadRenderOptions {
        summary: true,
        include_command: include_command.unwrap_or(true),
        ..PayloadRenderOptions::default()
    };

    let draining = job.handle.is_exited() && !job.handle.is_kill_pending();
    let already_finished = !job.is_running() || draining;
    let settle_wait_ms = KILL_SETTLE_WAIT_MS + graceful_ms;

    if !already_finished {
        job.handle.prepare_stop();
        let mut finished_rx = job.subscribe_finished();
        let mut kill_fail_rx = job.handle.subscribe_kill_failure();
        // Spawn stop task so an in-flight kill continues to completion even if `settle_wait_ms` elapses.
        let stop_handle = Arc::clone(&job.handle);
        let mut stop_task =
            tokio::spawn(async move { stop_handle.stop(KillReason::Kill, graceful_ms).await });

        let deadline = tokio::time::Instant::now() + Duration::from_millis(settle_wait_ms);
        let sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(sleep);

        let mut stop_completed = false;
        let mut wait_record_sync = false;
        loop {
            if !job.is_running() || job.kill_failed() {
                break;
            }
            tokio::select! {
                biased;
                changed = finished_rx.changed() => {
                    if *finished_rx.borrow() || changed.is_err() {
                        break;
                    }
                }
                changed = kill_fail_rx.changed() => {
                    if changed.is_ok() && job.kill_failed() {
                        break;
                    }
                }
                res = &mut stop_task, if !stop_completed => {
                    stop_completed = true;
                    if let Ok(stop_res) = res
                        && stop_res.kill_failed
                    {
                        break;
                    }
                    if job.handle.is_settled() && job.is_running() {
                        wait_record_sync = true;
                        break;
                    }
                }
                () = &mut sleep => break,
            }
        }
        if wait_record_sync {
            let _ = tokio::time::timeout(Duration::from_millis(200), job.wait_finished()).await;
        }

        let (mut result, snap) = job_payload_with_snapshot(&job, &render_opts, None);
        let still_running = snap.status == JobStatus::Running;
        if snap.kill_failed {
            let hint = if still_running && !job.handle.is_exited() {
                "The tree stop failed (kill_failed: true). Retry job_kill or stop the process by its pid."
            } else {
                EXITED_KILL_FAILED_HINT
            };
            result.insert("hint".to_string(), json!(hint));
            return Some(StopSummary::from_snapshot(result, &snap, true));
        }
        if still_running {
            result.insert(
                "hint".to_string(),
                json!(format!(
                    "The process tree is still winding down after {settle_wait_ms}ms. Retry job_kill to check its state."
                )),
            );
            return Some(StopSummary::from_snapshot(result, &snap, false));
        }
        if snap.killed_by.is_some() {
            if let Some(method) = job.handle.stop_method() {
                result.insert("stop_method".to_string(), json!(method));
            }
            result.insert(
                "hint".to_string(),
                json!(
                    "Process tree stopped. killed_by gives the reason. stop_method can be graceful or forced."
                ),
            );
            job.clear_retained_descendants();
            return Some(StopSummary::from_snapshot(result, &snap, false));
        }
    }

    // Shell already exited (or finished naturally during stop): verify / terminate any surviving descendants.
    let stop_res = job.handle.stop(KillReason::Kill, graceful_ms).await;
    if draining && job.is_running() {
        let _ = tokio::time::timeout(
            Duration::from_millis(KILL_SETTLE_WAIT_MS),
            job.wait_finished(),
        )
        .await;
    }

    let (mut result, snap) = job_payload_with_snapshot(&job, &render_opts, None);
    let still_running = snap.status == JobStatus::Running;
    let kill_failed = stop_res.kill_failed;

    if !kill_failed {
        result.insert("kill_failed".to_string(), json!(false));
        job.clear_retained_descendants();
        registry.discard_evicted_job(&job.job_id);
        if stop_res.stopped {
            if let Some(method) = stop_res.method.or_else(|| job.handle.stop_method()) {
                result.insert("stop_method".to_string(), json!(method));
            }
            result.insert(
                "hint".to_string(),
                json!("Stopped remaining descendants of the finished shell."),
            );
        } else {
            let hint = if already_finished {
                "the job had already finished; no process was killed."
            } else {
                "the job had already finished when the kill was requested; its exit code is its own."
            };
            result.insert("hint".to_string(), json!(hint));
        }
    } else {
        result.insert("kill_failed".to_string(), json!(true));
        let hint = stop_res.hint.unwrap_or_else(|| {
            "Could not confirm that the remaining descendants stopped.".to_string()
        });
        result.insert("hint".to_string(), json!(hint));
    }

    if still_running && !kill_failed {
        let prefix = if stop_res.stopped {
            "Stopped remaining descendants of the finished shell. "
        } else {
            ""
        };
        result.insert(
            "hint".to_string(),
            json!(format!(
                "{prefix}The shell has exited and output is still draining. Retry job_kill after the drain completes."
            )),
        );
    }

    Some(StopSummary::from_snapshot(result, &snap, kill_failed))
}

async fn stop_job_summary(req: &StopJobRequest, registry: &JobRegistry) -> StopSummary {
    let graceful_ms = req.graceful_ms.min(MAX_GRACEFUL_MS);
    let Some(mut summary) =
        stop_and_summarize(registry, &req.job_id, graceful_ms, req.include_command).await
    else {
        return StopSummary {
            payload: to_json_map(&MissingHandleOutcome::job_not_found(
                &req.job_id,
                unknown_job_hint(registry),
            )),
            error_code: Some(ErrorCode::JobNotFound.as_str().to_string()),
            still_running: false,
            kill_failed: false,
        };
    };

    if req.discard {
        let discarded = !summary.kill_failed
            && !summary.still_running
            && (registry.get_job(&req.job_id).is_none() || registry.discard_job(&req.job_id));
        summary
            .payload
            .insert("discarded".to_string(), json!(discarded));
    }

    summary
}

/// Stop one job's entire process tree, optionally discarding its handle and spill files once confirmed stopped.
pub async fn stop_job(req: &StopJobRequest, registry: &JobRegistry) -> Value {
    Value::Object(stop_job_summary(req, registry).await.payload)
}

/// Stop 1–16 jobs concurrently, preserving input order in `results` and prepending
/// `failure_summary` whenever any item fails or remains running.
pub async fn stop_jobs(req: &StopJobsRequest, registry: &JobRegistry) -> Value {
    stop_jobs_with_wire(req, registry, None).await
}

/// Stop 1–16 jobs concurrently and compact per-row fields if needed to keep every outcome
/// recoverable within the caller's MCP wire budget.
pub(crate) async fn stop_jobs_with_wire(
    req: &StopJobsRequest,
    registry: &JobRegistry,
    wire: Option<ShellWireBudget>,
) -> Value {
    let mut join_set = JoinSet::new();
    for (index, id) in req.job_ids.iter().enumerate() {
        let sub = StopJobRequest {
            job_id: id.clone(),
            graceful_ms: req.graceful_ms,
            discard: req.discard,
            include_command: req.include_command,
        };
        let reg = registry.clone();
        join_set.spawn(async move { (index, stop_job_summary(&sub, &reg).await) });
    }

    let mut slots: Vec<Option<StopSummary>> = (0..req.job_ids.len()).map(|_| None).collect();
    while let Some(joined) = join_set.join_next().await {
        let (index, summary) = joined.expect("stop_job task must not panic");
        slots[index] = Some(summary);
    }

    let mut failure_summary = Vec::new();
    let mut results = Vec::with_capacity(slots.len());
    for (index, slot) in slots.into_iter().enumerate() {
        let summary = slot.expect("every stop task completed");
        if summary.error_code.is_some() || summary.still_running || summary.kill_failed {
            let mut row = Map::new();
            row.insert("index".to_string(), json!(index));
            if let Some(code) = summary.error_code {
                if code == ErrorCode::JobNotFound.as_str() {
                    row.insert("status_known".to_string(), json!(false));
                }
                row.insert("error_code".to_string(), json!(code));
            }
            if summary.still_running {
                row.insert("still_running".to_string(), json!(true));
            }
            if summary.kill_failed {
                row.insert("kill_failed".to_string(), json!(true));
            }
            failure_summary.push(Value::Object(row));
        }
        results.push(Value::Object(summary.payload));
    }

    let mut out = Map::new();
    out.insert("ok".to_string(), json!(failure_summary.is_empty()));
    if !failure_summary.is_empty() {
        out.insert("failure_summary".to_string(), Value::Array(failure_summary));
    }
    out.insert("results".to_string(), Value::Array(results));
    let result = Value::Object(out);
    match wire {
        Some(wire) => fit_stop_outcomes(result, wire),
        None => result,
    }
}

fn hoist_row_field(rows: &mut [Value], field: &str) -> Vec<Value> {
    rows.iter_mut()
        .map(|row| {
            row.as_object_mut()
                .expect("stop outcome")
                .remove(field)
                .unwrap_or(Value::Null)
        })
        .collect()
}

fn fit_stop_outcomes(mut result: Value, wire: ShellWireBudget) -> Value {
    let all_not_found = result["results"]
        .as_array()
        .is_some_and(|rows| all_batch_items_rejected(rows));
    let wire = wire.without_structured();
    let fits = |val: &Value| wire.fits(val, all_not_found);
    if fits(&result) {
        return result;
    }

    for row in result["results"].as_array_mut().expect("stop outcomes") {
        row.as_object_mut()
            .expect("stop outcome")
            .retain(|key, value| {
                matches!(
                    key.as_str(),
                    "job_id" | "status" | "exit_code" | "error_code" | "discarded"
                ) || (key == "status_known" && value == false)
                    || (matches!(key.as_str(), "still_running" | "kill_failed") && value == true)
            });
    }
    if fits(&result) {
        return result;
    }

    result["by_input_order"] = json!(true);
    for row in result["results"].as_array_mut().expect("stop outcomes") {
        row.as_object_mut().expect("stop outcome").remove("job_id");
    }
    if fits(&result) {
        return result;
    }

    if let Some(map) = result.as_object_mut() {
        map.remove("failure_summary");
    }
    if fits(&result) {
        return result;
    }

    for row in result["results"].as_array_mut().expect("stop outcomes") {
        let obj = row.as_object_mut().expect("stop outcome");
        if obj.get("status_known") == Some(&Value::Bool(false)) {
            obj.remove("error_code");
        }
    }
    if all_not_found {
        result["error_code"] = json!(ErrorCode::JobNotFound.as_str());
    }
    if fits(&result) {
        return result;
    }

    if result["results"]
        .as_array()
        .expect("stop outcomes")
        .iter()
        .any(|row| row.get("status").is_some())
    {
        let statuses = hoist_row_field(
            result["results"].as_array_mut().expect("stop outcomes"),
            "status",
        );
        for (row, status) in result["results"]
            .as_array_mut()
            .expect("stop outcomes")
            .iter_mut()
            .zip(&statuses)
        {
            if status.as_str() == Some("running") {
                row.as_object_mut()
                    .expect("stop outcome")
                    .remove("still_running");
            }
        }
        result["statuses"] = json!(statuses);
        if fits(&result) {
            return result;
        }
    }

    for (field, hoisted_key) in [
        ("discarded", "discarded"),
        ("kill_failed", "kill_failed"),
        ("exit_code", "exit_codes"),
    ] {
        let has_field = result["results"]
            .as_array()
            .expect("stop outcomes")
            .iter()
            .any(|row| row.get(field).is_some());
        if !has_field {
            continue;
        }
        let values = hoist_row_field(
            result["results"].as_array_mut().expect("stop outcomes"),
            field,
        );
        result[hoisted_key] = json!(values);
        if fits(&result) {
            return result;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Runtime;
    use crate::jobs::registry::{JobMode, JobRegistration};
    use crate::jobs::service::test_support::{spawn_test_handle, system_exe, test_registry};

    #[tokio::test]
    async fn stop_job_and_batch_stop_jobs_handle_kill_discard_and_failure_summary() {
        let reg = test_registry();
        let handle = spawn_test_handle(
            system_exe("ping.exe"),
            vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
            true,
            None,
        );
        let running_job = reg
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some("k1".to_string()),
                runtime: Runtime::Bash,
                command: "ping 30".to_string(),
                cwd: r"C:\Temp".to_string(),
                handle,
                requested_timeout_ms: 0,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();

        let batch = stop_jobs(
            &StopJobsRequest {
                job_ids: vec![running_job.job_id.clone(), "job-missing".to_string()],
                graceful_ms: 0,
                discard: true,
                include_command: Some(false),
            },
            &reg,
        )
        .await;

        assert_eq!(batch["ok"], false);
        let keys: Vec<&str> = batch
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, vec!["ok", "failure_summary", "results"]);

        let summary = batch["failure_summary"].as_array().unwrap();
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0]["index"], 1);
        assert_eq!(summary[0]["error_code"], "JOB_NOT_FOUND");
        assert_eq!(summary[0]["status_known"], false);

        let results = batch["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["job_id"], running_job.job_id);
        assert_eq!(results[0]["still_running"], false);
        assert_eq!(results[0]["killed_by"], "kill");
        assert_eq!(results[0]["discarded"], true);
        assert!(results[0].get("command").is_none());
        assert!(
            reg.get_job(&running_job.job_id).is_none(),
            "discard: true must remove stopped job from registry"
        );
        assert_eq!(results[1]["error_code"], "JOB_NOT_FOUND");
        assert_eq!(results[1]["status_known"], false);
    }

    #[tokio::test]
    async fn retry_stop_job_clears_stale_kill_failed_before_waiting() {
        let reg = test_registry();
        let handle = spawn_test_handle(
            system_exe("ping.exe"),
            vec!["-n".to_string(), "30".to_string(), "127.0.0.1".to_string()],
            true,
            None,
        );
        let running_job = reg
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some("k-retry".to_string()),
                runtime: Runtime::Bash,
                command: "ping 30".to_string(),
                cwd: r"C:\Temp".to_string(),
                handle,
                requested_timeout_ms: 0,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();

        running_job.handle.simulate_kill_failure_for_test();
        assert!(running_job.kill_failed());

        let summary = stop_job_summary(
            &StopJobRequest {
                job_id: running_job.job_id.clone(),
                graceful_ms: 0,
                discard: false,
                include_command: Some(false),
            },
            &reg,
        )
        .await;
        assert!(
            !summary.kill_failed,
            "retry job_kill must clear stale kill_failed before polling: {:?}",
            summary.payload
        );
        assert_eq!(summary.payload["still_running"], false);
        assert_eq!(summary.payload["killed_by"], "kill");
        assert_eq!(summary.payload["kill_failed"], false);

        reg.kill_all_jobs().await;
    }

    #[test]
    fn largest_batch_stop_keeps_all_sixteen_outcomes_within_one_kib() {
        use crate::mcp::is_tool_level_error_payload;
        use crate::shared::limits::MAX_BATCH_COMMANDS;

        for compact in [false, true] {
            let wire = ShellWireBudget::new(1024, false, compact);

            // Case 1: 16 killed jobs with full-width negative exit codes and discard:true.
            let rows: Vec<Value> = (0..MAX_BATCH_COMMANDS)
                .map(|i| {
                    json!({
                        "job_id": format!("job-{i:016x}"),
                        "status": "killed",
                        "exit_code": i32::MIN,
                        "still_running": false,
                        "kill_failed": false,
                        "discarded": true,
                        "hint": "the whole process tree was killed",
                    })
                })
                .collect();
            let fitted = fit_stop_outcomes(json!({"ok": true, "results": rows}), wire);
            assert!(wire.fits(&fitted, false), "compact={compact}: {fitted}");
            assert_eq!(fitted["by_input_order"], true);
            assert_eq!(
                fitted["results"].as_array().unwrap().len(),
                MAX_BATCH_COMMANDS
            );
            assert!(!is_tool_level_error_payload(&fitted));
            for i in 0..MAX_BATCH_COMMANDS {
                let status = fitted["results"][i]["status"]
                    .as_str()
                    .or_else(|| fitted["statuses"][i].as_str());
                assert_eq!(status, Some("killed"));
                let exit = fitted["results"][i]["exit_code"]
                    .as_i64()
                    .or_else(|| fitted["exit_codes"][i].as_i64());
                assert_eq!(exit, Some(i64::from(i32::MIN)));
                let discarded = fitted["results"][i]["discarded"]
                    .as_bool()
                    .or_else(|| fitted["discarded"][i].as_bool());
                assert_eq!(discarded, Some(true));
            }

            // Case 2: 16 all-missing jobs preserve isError classification.
            let missing_rows: Vec<Value> = (0..MAX_BATCH_COMMANDS)
                .map(|i| {
                    json!({
                        "job_id": format!("job-missing-{i:02}"),
                        "status_known": false,
                        "error_code": "JOB_NOT_FOUND",
                        "hint": "unknown job",
                    })
                })
                .collect();
            let missing_summary: Vec<Value> = (0..MAX_BATCH_COMMANDS)
                .map(|i| json!({"index": i, "status_known": false, "error_code": "JOB_NOT_FOUND"}))
                .collect();
            let fitted_missing = fit_stop_outcomes(
                json!({"ok": false, "failure_summary": missing_summary, "results": missing_rows}),
                wire,
            );
            assert!(
                wire.fits(&fitted_missing, true),
                "compact={compact}: {fitted_missing}"
            );
            assert!(is_tool_level_error_payload(&fitted_missing));
            assert_eq!(
                fitted_missing["results"].as_array().unwrap().len(),
                MAX_BATCH_COMMANDS
            );
            for i in 0..MAX_BATCH_COMMANDS {
                assert_eq!(fitted_missing["results"][i]["status_known"], false);
            }

            // Case 3: Pathological 16-job worst case (running + kill_failed + i32::MIN + discard:false).
            let worst_rows: Vec<Value> = (0..MAX_BATCH_COMMANDS)
                .map(|i| {
                    json!({
                        "job_id": format!("job-{i:016x}"),
                        "status": "running",
                        "exit_code": i32::MIN,
                        "still_running": true,
                        "kill_failed": true,
                        "discarded": false,
                    })
                })
                .collect();
            let worst_summary: Vec<Value> = (0..MAX_BATCH_COMMANDS)
                .map(|i| json!({"index": i, "still_running": true, "kill_failed": true}))
                .collect();
            let fitted_worst = fit_stop_outcomes(
                json!({"ok": false, "failure_summary": worst_summary, "results": worst_rows}),
                wire,
            );
            assert!(
                wire.fits(&fitted_worst, false),
                "compact={compact}: {fitted_worst}"
            );
            assert_eq!(fitted_worst["by_input_order"], true);
            assert_eq!(
                fitted_worst["results"].as_array().unwrap().len(),
                MAX_BATCH_COMMANDS
            );
            for i in 0..MAX_BATCH_COMMANDS {
                let status = fitted_worst["results"][i]["status"]
                    .as_str()
                    .or_else(|| fitted_worst["statuses"][i].as_str());
                assert_eq!(status, Some("running"));
                let kill_failed = fitted_worst["results"][i]["kill_failed"]
                    .as_bool()
                    .or_else(|| fitted_worst["kill_failed"][i].as_bool());
                assert_eq!(kill_failed, Some(true));
                let discarded = fitted_worst["results"][i]["discarded"]
                    .as_bool()
                    .or_else(|| fitted_worst["discarded"][i].as_bool());
                assert_eq!(discarded, Some(false));
                let exit = fitted_worst["results"][i]["exit_code"]
                    .as_i64()
                    .or_else(|| fitted_worst["exit_codes"][i].as_i64());
                assert_eq!(exit, Some(i64::from(i32::MIN)));
            }
        }
    }
}
