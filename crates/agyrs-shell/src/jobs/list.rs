//! Lists all matching jobs and retained logs from a single registry snapshot.

use crate::jobs::registry::{JobRecord, JobRegistry, JobStatus, RetainedLogRecord};
use crate::jobs::service::{
    PayloadRenderOptions, attach_silence_report, directory_key, job_payload,
};
use crate::shared::limits::{MAX_ACTIVE_PROCESSES, MAX_BACKGROUND_JOBS};
use crate::shared::present::{ShellWireBudget, exceeds_screen_budget};
use crate::shared::preview::clip_utf16;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const LIST_FIELD_PREVIEW_UTF16: usize = 256;

/// Status filter for [`list_job_summaries`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobListStatus {
    #[default]
    All,
    Running,
    Completed,
    Failed,
}

/// Query parameters for `job_list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobListRequest {
    #[serde(default)]
    pub status: JobListStatus,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub include_logs: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_cursor: Option<String>,
}

enum ListEntry {
    Job(Arc<JobRecord>),
    Log(Arc<RetainedLogRecord>),
}

impl ListEntry {
    fn seq(&self) -> u64 {
        match self {
            Self::Job(j) => j.seq,
            Self::Log(l) => l.seq,
        }
    }

    fn cwd(&self) -> &str {
        match self {
            Self::Job(j) => &j.cwd,
            Self::Log(l) => &l.cwd,
        }
    }

    fn matches_status(&self, status: JobListStatus) -> bool {
        match self {
            Self::Job(job) => {
                let snap = job.state_snapshot();
                match status {
                    JobListStatus::All => true,
                    JobListStatus::Running => snap.status == JobStatus::Running,
                    JobListStatus::Completed => snap.status != JobStatus::Running,
                    JobListStatus::Failed => {
                        snap.status != JobStatus::Running
                            && (snap.kill_failed
                                || snap.timed_out
                                || (snap.status == JobStatus::Exited && snap.exit_code != Some(0)))
                    }
                }
            }
            Self::Log(log) => match status {
                JobListStatus::All | JobListStatus::Completed => true,
                JobListStatus::Running => false,
                JobListStatus::Failed => log.failed || log.timed_out || log.exit_code != 0,
            },
        }
    }
}

fn preview_list_fields(mut summary: Map<String, Value>) -> Map<String, Value> {
    for field in ["command", "cwd"] {
        if let Some(val) = summary.get(field).and_then(Value::as_str) {
            let (clipped, was_clipped) = clip_utf16(val, LIST_FIELD_PREVIEW_UTF16);
            if was_clipped {
                summary.insert("summary_truncated".to_string(), json!(true));
                summary.insert(field.to_string(), json!(clipped));
            }
        }
    }
    summary
}

fn log_summary_value(log: &RetainedLogRecord) -> Value {
    json!({
        "log_id": log.log_id,
        "audit_id": log.audit_id,
        "exit_code": log.exit_code,
        "stdout_bytes": log.stdout.total_bytes(),
        "stderr_bytes": log.stderr.total_bytes(),
    })
}

/// Return every matching handle. Shorten job details if the full summaries exceed the compact budget.
pub fn list_job_summaries(
    registry: &JobRegistry,
    req: &JobListRequest,
    compact_screen_budget: Option<usize>,
) -> Value {
    req.summaries(registry, compact_screen_budget, None)
}

impl JobListRequest {
    pub(crate) fn summaries(
        &self,
        registry: &JobRegistry,
        compact_screen_budget: Option<usize>,
        wire: Option<ShellWireBudget>,
    ) -> Value {
        let mut result = collect_summaries(registry, self);
        let over_budget = |value: &Value| {
            compact_screen_budget.is_some_and(|budget| exceeds_screen_budget(value, budget, false))
                || wire.is_some_and(|budget| !budget.fits(value, false))
        };
        if !over_budget(&result) {
            return result;
        }
        if let Some(rows) = result["jobs"].as_array_mut() {
            for row in rows {
                if let Some(fields) = row.as_object_mut() {
                    fields.retain(|key, _| {
                        matches!(key.as_str(), "job_id" | "status" | "exit_code" | "audit_id")
                    });
                    fields.insert("summary_truncated".to_string(), json!(true));
                }
            }
        }
        // Retain every handle. MCP can page the IDs if even this projection is too large.
        if over_budget(&result) {
            for (collection, id) in [("jobs", "job_id"), ("logs", "log_id")] {
                if let Some(rows) = result.get_mut(collection).and_then(Value::as_array_mut) {
                    for row in rows {
                        if let Some(fields) = row.as_object_mut() {
                            fields.retain(|key, _| key == id);
                        }
                    }
                }
            }
            result["summary_truncated"] = json!(true);
        }
        result
    }
}

fn collect_summaries(registry: &JobRegistry, req: &JobListRequest) -> Value {
    let snap = registry.list_snapshot(req.include_logs);
    let mut result = json!({
        "running_total": snap.running_total,
        "active_total": snap.active_total,
        "running_background": snap.running_background,
        "limit": MAX_BACKGROUND_JOBS,
        "active_process_limit": MAX_ACTIVE_PROCESSES
    });

    let mut entries: Vec<ListEntry> = snap.jobs.into_iter().map(ListEntry::Job).collect();
    if req.include_logs {
        entries.extend(snap.logs.into_iter().map(ListEntry::Log));
        entries.sort_by_key(ListEntry::seq);
    }

    let mut job_rows: Vec<Value> = Vec::new();
    let mut log_rows: Option<Vec<Value>> = if req.include_logs {
        Some(Vec::new())
    } else {
        None
    };
    for entry in entries {
        if !entry.matches_status(req.status) {
            continue;
        }
        if let Some(ref target_cwd) = req.cwd
            && entry.cwd() != target_cwd.as_str()
            && directory_key(entry.cwd()) != directory_key(target_cwd)
        {
            continue;
        }

        match &entry {
            ListEntry::Job(job) => {
                let summary_opts = PayloadRenderOptions {
                    summary: true,
                    skip_spill_stat: true,
                    include_command: true,
                    ..PayloadRenderOptions::default()
                };
                let mut summary = job_payload(job, &summary_opts);
                if job.is_running() {
                    attach_silence_report(&mut summary, &job.handle);
                }
                let clipped = preview_list_fields(summary);
                job_rows.push(Value::Object(clipped));
            }
            ListEntry::Log(log) => {
                if let Some(ref mut logs) = log_rows {
                    logs.push(log_summary_value(log));
                }
            }
        }
    }
    result["jobs"] = Value::Array(job_rows);
    if let Some(logs) = log_rows {
        result["logs"] = Value::Array(logs);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Runtime;
    use crate::jobs::registry::{JobMode, JobRegistration, RetainedLogRegistration};
    use crate::jobs::service::test_support::{spawn_test_handle, system_exe, test_registry};
    use crate::output::{OutputChannel, StreamEncoding};

    fn spawn_job_with_cmd(
        reg: &JobRegistry,
        cmd_line: &str,
        cwd: &str,
        command_label: &str,
        merge_stderr: bool,
        audit_id: Option<&str>,
    ) -> Arc<JobRecord> {
        let handle = spawn_test_handle(
            system_exe("cmd.exe"),
            vec!["/d".to_string(), "/c".to_string(), cmd_line.to_string()],
            merge_stderr,
            None,
        );
        reg.register_job(JobRegistration {
            mode: JobMode::Background,
            audit_id: audit_id.map(str::to_string),
            runtime: Runtime::Bash,
            command: command_label.to_string(),
            cwd: cwd.to_string(),
            handle,
            requested_timeout_ms: 0,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn list_job_summaries_filters_and_keeps_handles_under_small_budgets() {
        let reg = test_registry();

        let long_cmd = format!("echo {}", "c".repeat(400));
        let j1 = spawn_job_with_cmd(
            &reg,
            "echo ok",
            r"C:\Users\Demo\Proj\",
            &long_cmd,
            false,
            Some("aud-1"),
        );
        j1.wait_finished().await;

        let j2 = spawn_job_with_cmd(
            &reg,
            "exit /b 3",
            r"D:\Other",
            "failing cmd",
            false,
            Some("aud-2"),
        );
        j2.wait_finished().await;

        let l1 = reg.register_log(RetainedLogRegistration {
            audit_id: Some("aud-log-1".to_string()),
            runtime: Runtime::Bash,
            cwd: r"c:\users\demo\proj".to_string(),
            merge_stderr: false,
            stdout: OutputChannel::new(StreamEncoding::Auto, true),
            stderr: OutputChannel::new(StreamEncoding::Auto, true),
            exit_code: 0,
            failed: false,
            timed_out: false,
            killed_by: None,
        });

        // 1. CWD matching is Windows case-insensitive & trailing-separator tolerant.
        let by_cwd = list_job_summaries(
            &reg,
            &JobListRequest {
                cwd: Some(r"c:/users/demo/proj".to_string()),
                include_logs: true,
                ..JobListRequest::default()
            },
            None,
        );
        assert_eq!(by_cwd["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(by_cwd["jobs"][0]["job_id"], j1.job_id);
        assert_eq!(by_cwd["jobs"][0]["summary_truncated"], true);
        assert!(
            by_cwd["jobs"][0]["command"]
                .as_str()
                .unwrap()
                .encode_utf16()
                .count()
                <= LIST_FIELD_PREVIEW_UTF16
        );
        assert_eq!(by_cwd["logs"].as_array().unwrap().len(), 1);
        assert_eq!(by_cwd["logs"][0]["log_id"], l1.log_id);

        // 2. Status=failed returns only non-zero exited / failed job j2.
        let failed = list_job_summaries(
            &reg,
            &JobListRequest {
                status: JobListStatus::Failed,
                ..JobListRequest::default()
            },
            None,
        );
        assert_eq!(failed["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(failed["jobs"][0]["job_id"], j2.job_id);

        let bounded = list_job_summaries(
            &reg,
            &JobListRequest {
                include_logs: true,
                ..JobListRequest::default()
            },
            Some(256),
        );
        assert_eq!(bounded["jobs"].as_array().unwrap().len(), 2);
        assert_eq!(bounded["jobs"][0]["job_id"], j1.job_id);
        assert_eq!(bounded["jobs"][1]["job_id"], j2.job_id);
        assert_eq!(bounded["summary_truncated"], true);
        assert_eq!(bounded["logs"][0].as_object().unwrap().len(), 1);
        assert_eq!(bounded["logs"][0]["log_id"], l1.log_id);
        assert!(bounded.get("next_cursor").is_none());
    }

    #[tokio::test]
    async fn job_list_sees_retained_job_immediately_after_exit_notification() {
        use crate::exec::{ProcessHandle, ProcessHandleArgs};
        use crate::win32::{SpawnSpec, spawn_process};

        let cmd_exe = system_exe("cmd.exe");
        assert!(cmd_exe.is_file(), "cmd.exe must exist");

        // Verify Windows CommandJob with a live background descendant stays retained.
        let reg_win = test_registry();
        let spawned_win = spawn_process(&SpawnSpec {
            executable: cmd_exe,
            args: vec![
                "/d".to_string(),
                "/c".to_string(),
                "start /b ping.exe -n 15 127.0.0.1 >NUL 2>NUL <NUL & exit 0".to_string(),
            ],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        })
        .expect("spawn cmd with background ping descendant");
        let handle_win = ProcessHandle::from_spawned(ProcessHandleArgs {
            spawned: spawned_win,
            runtime: Runtime::Bash,
            cwd: std::env::temp_dir(),
            merge_stderr: false,
            stdout_encoding: StreamEncoding::Auto,
            stderr_encoding: StreamEncoding::Auto,
            strip_ansi: true,
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
            stdin_bytes: None,
            temp_script: None,
        })
        .unwrap();
        let job_win = reg_win
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some("aud-win-retain".to_string()),
                runtime: Runtime::Bash,
                command: "ping &".to_string(),
                cwd: std::env::temp_dir().display().to_string(),
                handle: handle_win,
                requested_timeout_ms: 0,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();
        job_win.wait_finished().await;
        let win_list = list_job_summaries(&reg_win, &JobListRequest::default(), None);
        assert_eq!(win_list["active_total"], 1, "win_list={win_list}");
        assert_eq!(win_list["running_total"], 0, "win_list={win_list}");
        assert_eq!(win_list["jobs"][0]["job_id"], job_win.job_id);
        assert_eq!(win_list["jobs"][0]["status"], "exited");

        let running = list_job_summaries(
            &reg_win,
            &JobListRequest {
                status: JobListStatus::Running,
                ..Default::default()
            },
            None,
        );
        assert!(running["jobs"].as_array().unwrap().is_empty());
        assert_eq!(running["running_background"], 0);
        assert_eq!(running["active_total"], 1);

        let secret_job = spawn_job_with_cmd(
            &reg_win,
            "echo ok",
            r"C:\Work",
            "curl -H \"Authorization: Bearer sk-1234567890abcdef1234\" https://user:secretpass@example.com ghp_1234567890abcdef1234567890",
            false,
            Some("aud-redact"),
        );
        secret_job.wait_finished().await;
        let redacted_list = list_job_summaries(&reg_win, &JobListRequest::default(), None);
        let listed_cmd = redacted_list["jobs"]
            .as_array()
            .expect("jobs array")
            .iter()
            .find(|row| row["job_id"] == secret_job.job_id)
            .and_then(|row| row["command"].as_str())
            .expect("listed command");
        assert!(
            !listed_cmd.contains("secretpass"),
            "listed_cmd={listed_cmd}"
        );
        assert!(
            !listed_cmd.contains("ghp_1234567890"),
            "listed_cmd={listed_cmd}"
        );
        assert!(
            !listed_cmd.contains("sk-1234567890"),
            "listed_cmd={listed_cmd}"
        );

        reg_win.kill_all_jobs().await;
    }
}
