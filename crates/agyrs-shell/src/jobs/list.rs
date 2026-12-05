//! Lists all matching jobs and retained logs from a single registry snapshot.

use crate::exec::Runtime;
use crate::jobs::registry::{JobRecord, JobRegistry, JobStatus, RetainedLogRecord};
use crate::jobs::service::{
    PayloadRenderOptions, attach_silence_report, directory_key, job_payload,
};
use crate::shared::limits::{MAX_ACTIVE_PROCESSES, MAX_BACKGROUND_JOBS};
use crate::shared::present::exceeds_screen_budget;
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

    fn runtime(&self) -> Runtime {
        match self {
            Self::Job(j) => j.runtime,
            Self::Log(l) => l.runtime,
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
            && directory_key(entry.cwd(), entry.runtime())
                != directory_key(target_cwd, entry.runtime())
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
    if compact_screen_budget.is_some_and(|budget| exceeds_screen_budget(&result, budget, false))
        && let Some(rows) = result["jobs"].as_array_mut()
    {
        for row in rows {
            if let Some(fields) = row.as_object_mut() {
                fields.retain(|key, _| {
                    matches!(key.as_str(), "job_id" | "status" | "exit_code" | "audit_id")
                });
                fields.insert("summary_truncated".to_string(), json!(true));
            }
        }
    }
    // At small configured budgets retain every handle even if IDs alone exceed the preview size.
    if compact_screen_budget.is_some_and(|budget| exceeds_screen_budget(&result, budget, false)) {
        for (collection, id) in [("jobs", "job_id"), ("logs", "log_id")] {
            if let Some(rows) = result[collection].as_array_mut() {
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

#[cfg(test)]
mod tests {
    use super::*;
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
            distro: None,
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

        // 5. WSL directory_key preserves case and trailing space while trimming only trailing '/'.
        assert_eq!(directory_key("/tmp/Demo /", Runtime::Wsl), "/tmp/Demo ");
        assert_eq!(directory_key("/tmp/demo/", Runtime::Wsl), "/tmp/demo");
        assert_ne!(
            directory_key("/tmp/Demo", Runtime::Wsl),
            directory_key("/tmp/demo", Runtime::Wsl)
        );
    }

    #[tokio::test]
    async fn job_list_sees_retained_job_immediately_after_exit_notification() {
        use crate::env::detect_python;
        use crate::exec::{
            ProcessHandle, ProcessHandleArgs, drain_session_daemons_sync,
            spawn_mock_session_guard_for_test,
        };
        use crate::win32::{SpawnSpec, spawn_process};
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        let py_script = concat!(
            "import sys, time\n",
            "sys.stdout.write('ready\\n'); sys.stdout.flush()\n",
            "for line in sys.stdin:\n",
            "    parts = line.strip().split(' ')\n",
            "    if parts[0] == 'WATCH' and len(parts) == 2:\n",
            "        time.sleep(0.06)\n",
            "        sys.stdout.write('RETAINED ' + parts[1] + '\\n'); sys.stdout.flush()\n",
        );
        let ps_script = r#"
[Console]::Out.Write("ready`n"); [Console]::Out.Flush()
while ($null -ne ($line = [Console]::In.ReadLine())) {
  $parts = $line.Split(' ', 3)
  if ($parts[0] -eq 'WATCH') {
    Start-Sleep -Milliseconds 60
    [Console]::Out.Write("RETAINED $($parts[1])`n"); [Console]::Out.Flush()
  }
}
"#;
        let (exe, args) = if let Ok(py) =
            detect_python(false, Duration::from_secs(5), CancellationToken::new()).await
        {
            (
                py,
                vec!["-u".to_string(), "-c".to_string(), py_script.to_string()],
            )
        } else {
            let ps = system_exe(r"WindowsPowerShell\v1.0\powershell.exe");
            assert!(
                ps.is_file(),
                "Python or Windows PowerShell must exist for mock guard"
            );
            (
                ps,
                vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    ps_script.to_string(),
                ],
            )
        };

        let session_id = 930_000_001;
        let distro = "MockRetainRaceDistro";
        let guard = spawn_mock_session_guard_for_test(session_id, distro, exe, args);
        assert!(
            guard.wait_ready_blocking(Duration::from_secs(10)),
            "mock session guard must become ready"
        );
        let unit_name = "agyrs-shell-retain-race-u1";
        let wsl_ctrl = guard.bind_control(
            PathBuf::from(r"C:\__agyrs_shell_nonexistent_wsl__.exe"),
            distro,
            unit_name,
        );

        let cmd_exe = system_exe("cmd.exe");
        assert!(cmd_exe.is_file(), "cmd.exe must exist");
        let spawned = spawn_process(&SpawnSpec {
            executable: cmd_exe.clone(),
            args: vec!["/d".to_string(), "/c".to_string(), "exit 0".to_string()],
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            has_stdin: false,
            merge_stderr: false,
            use_job: true,
        })
        .expect("spawn fast-exiting direct shell");
        let handle = ProcessHandle::from_spawned(ProcessHandleArgs {
            spawned,
            runtime: Runtime::Wsl,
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
            wsl: Some(Arc::clone(&wsl_ctrl)),
        })
        .unwrap();

        let reg = test_registry();
        let job = reg
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some("aud-retain-race".to_string()),
                runtime: Runtime::Wsl,
                distro: Some(distro.to_string()),
                command: "echo fast-exit &".to_string(),
                cwd: "/tmp".to_string(),
                handle,
                requested_timeout_ms: 0,
                queued_ms: 0,
                warnings: Vec::new(),
                spawn_error: None,
            })
            .unwrap();

        let stop_poll = Arc::new(AtomicBool::new(false));
        let min_active = Arc::new(AtomicUsize::new(usize::MAX));
        let poller_stop = Arc::clone(&stop_poll);
        let poller_min = Arc::clone(&min_active);
        let poller_reg = reg.clone();
        let poller = tokio::spawn(async move {
            while !poller_stop.load(Ordering::Acquire) {
                let snap = list_job_summaries(&poller_reg, &JobListRequest::default(), None);
                let active = snap["active_total"].as_u64().unwrap_or(0) as usize;
                poller_min.fetch_min(active, Ordering::AcqRel);
                assert_eq!(
                    snap["jobs"].as_array().unwrap().len(),
                    1,
                    "job must stay visible across settlement: {snap}"
                );
                tokio::task::yield_now().await;
            }
        });

        job.wait_finished().await;
        let immediate = list_job_summaries(&reg, &JobListRequest::default(), None);
        stop_poll.store(true, Ordering::Release);
        poller.await.unwrap();

        assert_eq!(
            min_active.load(Ordering::Acquire),
            1,
            "job_list must never observe transient active_total: 0 across exit transition"
        );
        assert_eq!(immediate["active_total"], 1, "immediate={immediate}");
        assert_eq!(immediate["running_total"], 0, "immediate={immediate}");
        let rows = immediate["jobs"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["job_id"], job.job_id);
        assert_eq!(rows[0]["status"], "exited");
        assert_eq!(rows[0]["still_running"], false);

        drain_session_daemons_sync(session_id);
        let _ = guard.monitor.join();
        assert!(reg.discard_evicted_job(&job.job_id) || reg.get_job(&job.job_id).is_some());

        // Also verify Windows CommandJob with a live background descendant stays retained.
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
            wsl: None,
        })
        .unwrap();
        let job_win = reg_win
            .register_job(JobRegistration {
                mode: JobMode::Background,
                audit_id: Some("aud-win-retain".to_string()),
                runtime: Runtime::Bash,
                distro: None,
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
        reg_win.kill_all_jobs().await;
    }
}
