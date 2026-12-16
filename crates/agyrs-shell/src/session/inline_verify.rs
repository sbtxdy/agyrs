//! Deadline-bound verification on an independent slot, sharing the session's job objects and log registry.

use crate::audit::AuditRecord;
use crate::env::{DetectError, build_child_env, detect_bash, detect_pwsh, detect_python};
use crate::exec::{
    ExecOptions, FailureHintSettings, KillReason, LaunchRequest, Runtime, launch_with_interpreter,
};
use crate::jobs::{JobMode, JobRegistration, JobRegistry, RetainedLogRegistration};
use crate::output::{ChannelConfig, OutputChannel, capture_verify_preview};
use crate::session::admission::policy::check_command_policy;
use crate::session::admission::{approval_guidance, build_exec_audit, spawn_session_audit};
use crate::session::semaphore::AcquireError;
use crate::session::service::{ExecutionService, ensure_server_job_attached, new_audit_id};
use crate::shared::limits::{
    EXIT_DRAIN_HARD_CAP_MS, KILL_GRACE_MS, MAX_INLINE_VERIFY_STREAM_BYTES,
};
#[cfg(test)]
use crate::shared::tools::ReachableExits;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub struct InlineVerifyRequest {
    pub command: String,
    pub cwd: PathBuf,
    pub deadline: Instant,
    pub capture_bytes: usize,
    pub runtime: Option<Runtime>,
    pub foreground_wait_ms: Option<u64>,
    pub retain_log: bool,
}

pub struct PendingRetainedLog {
    jobs: Arc<JobRegistry>,
    registration: Option<RetainedLogRegistration>,
}

impl std::fmt::Debug for PendingRetainedLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PendingRetainedLog")
    }
}

impl PendingRetainedLog {
    pub fn retain(mut self) -> String {
        let Some(registration) = self.registration.take() else {
            return String::new();
        };
        self.jobs.register_log(registration).log_id.clone()
    }
}

impl Drop for PendingRetainedLog {
    fn drop(&mut self) {
        if let Some(registration) = self.registration.take() {
            registration.stdout.remove_spill_file();
            registration.stderr.remove_spill_file();
        }
    }
}

#[derive(Debug, Default)]
pub struct InlineVerifyOutput {
    pub job_id: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    /// Distinct filtered names on a failed child exit, separate from the captured streams.
    pub scrubbed_env_count: Option<usize>,
    pub timed_out: bool,
    pub killed_by: Option<KillReason>,
    pub pending_log: Option<PendingRetainedLog>,
    pub capture_truncated: bool,
    pub error: Option<String>,
}

impl InlineVerifyOutput {
    pub fn retain_log(&mut self) -> Option<String> {
        self.pending_log.take().map(PendingRetainedLog::retain)
    }

    fn stopped(reason: KillReason) -> Self {
        Self {
            timed_out: reason == KillReason::Timeout,
            killed_by: Some(reason),
            error: (reason != KillReason::Timeout)
                .then(|| format!("Verification cancelled ({reason})")),
            ..Self::default()
        }
    }

    fn failure(message: impl Into<String>) -> Self {
        Self {
            error: Some(message.into()),
            ..Self::default()
        }
    }
}

fn detection_failure(error: DetectError) -> InlineVerifyOutput {
    match error {
        DetectError::Timeout { .. } => InlineVerifyOutput::stopped(KillReason::Timeout),
        DetectError::Cancelled => InlineVerifyOutput::stopped(KillReason::Kill),
        DetectError::NotFound { .. } => InlineVerifyOutput::failure(format!("{error}")),
    }
}

fn preview_limits(cap: usize) -> (usize, usize) {
    let head = if cap >= 4 { cap / 4 } else { cap };
    (head, cap - head)
}

fn preview_channel((head, tail): (usize, usize)) -> OutputChannel {
    // Keep enough context to identify a split UTF-8 scalar without enlarging the preview.
    OutputChannel::with_config(ChannelConfig {
        memory_cap: head + 3,
        tail_capacity: tail + 3,
        spill_cap: 0,
        strip_ansi: false,
        ..ChannelConfig::default()
    })
}

type PreviewDecoder = fn(&[u8], bool, bool) -> String;

fn sanitize_inline_verify_env(env: &mut Vec<(String, String)>) {
    env.retain(|(key, _)| {
        !key.eq_ignore_ascii_case("AGYRS_IPC_ENDPOINT")
            && !key.eq_ignore_ascii_case("AGYRS_IPC_TOKEN")
            && !key.eq_ignore_ascii_case("AGYRS_NO_IPC")
    });
    env.push(("AGYRS_NO_IPC".to_owned(), "1".to_owned()));
    if !env.iter().any(|(key, _)| key.eq_ignore_ascii_case("CI")) {
        env.push(("CI".to_owned(), "1".to_owned()));
    }
}

struct VerifyInFlightGuard {
    service: Arc<ExecutionService>,
}

impl VerifyInFlightGuard {
    fn enter(service: Arc<ExecutionService>) -> Self {
        service.verify_in_flight.fetch_add(1, Ordering::AcqRel);
        Self { service }
    }
}

impl Drop for VerifyInFlightGuard {
    fn drop(&mut self) {
        self.service.verify_in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

struct VerifyTrackedGuard<'a> {
    counter: &'a std::sync::atomic::AtomicUsize,
}

impl<'a> VerifyTrackedGuard<'a> {
    fn enter(counter: &'a std::sync::atomic::AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter }
    }
}

impl Drop for VerifyTrackedGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ExecutionService {
    /// Run exactly once and keep the original output channels available for log_read.
    /// Dropping the caller wakes the owned operation so a blocking CreateProcessW which has
    /// already begun always has a consumer to acquire and stop the resulting Job Object.
    pub async fn execute_inline_verify(
        self: &Arc<Self>,
        req: InlineVerifyRequest,
        cancel: CancellationToken,
    ) -> InlineVerifyOutput {
        self.execute_verification(req, cancel, None, "apply_edits.verify")
            .await
    }

    /// Let the caller use its established byte-decoding policy for head/tail seams and legacy text.
    pub async fn execute_inline_verify_with_decoder(
        self: &Arc<Self>,
        req: InlineVerifyRequest,
        cancel: CancellationToken,
        decode: fn(&[u8], bool, bool) -> String,
    ) -> InlineVerifyOutput {
        self.execute_verification(req, cancel, Some(decode), "apply_edits.verify")
            .await
    }

    /// Run a standalone CLI verification with its own audit source and the same process owner.
    pub async fn execute_standalone_verify(
        self: &Arc<Self>,
        req: InlineVerifyRequest,
        cancel: CancellationToken,
    ) -> InlineVerifyOutput {
        self.execute_verification(req, cancel, None, "verify").await
    }

    /// Use the caller's decoder for standalone verification of non-UTF-16 output.
    pub async fn execute_standalone_verify_with_decoder(
        self: &Arc<Self>,
        req: InlineVerifyRequest,
        cancel: CancellationToken,
        decode: fn(&[u8], bool, bool) -> String,
    ) -> InlineVerifyOutput {
        self.execute_verification(req, cancel, Some(decode), "verify")
            .await
    }

    async fn execute_verification(
        self: &Arc<Self>,
        req: InlineVerifyRequest,
        cancel: CancellationToken,
        decode: Option<PreviewDecoder>,
        audit_tool: &'static str,
    ) -> InlineVerifyOutput {
        if req.foreground_wait_ms.is_some() && !self.can_handoff() {
            return InlineVerifyOutput::failure("verify_foreground_wait_ms requires job_wait.");
        }
        let operation = cancel.child_token();
        let _cancel_on_drop = operation.clone().drop_guard();
        let service = Arc::clone(self);
        let in_flight_guard = VerifyInFlightGuard::enter(Arc::clone(&service));
        match tokio::spawn(async move {
            let _in_flight_guard = in_flight_guard;
            service.run_verify(req, operation, decode, audit_tool).await
        })
        .await
        {
            Ok(output) => output,
            Err(error) => InlineVerifyOutput::failure(error.to_string()),
        }
    }

    async fn run_verify(
        &self,
        req: InlineVerifyRequest,
        cancel: CancellationToken,
        decode: Option<PreviewDecoder>,
        audit_tool: &'static str,
    ) -> InlineVerifyOutput {
        let _permit = match self
            .verify_slots
            .acquire(req.deadline, cancel.clone(), self.shutdown.clone())
            .await
        {
            Ok(permit) => permit,
            Err(reason) => {
                return InlineVerifyOutput::stopped(match reason {
                    AcquireError::Cancelled => KillReason::Kill,
                    AcquireError::Closed => KillReason::Shutdown,
                    AcquireError::Timeout => KillReason::Timeout,
                });
            }
        };
        let deadline = tokio::time::Instant::from_std(req.deadline);
        let runtime = req.runtime.unwrap_or(Runtime::Bash);
        if let Err(reason) =
            check_command_policy(&req.command, runtime, &req.cwd, &self.read_only_dirs)
        {
            return InlineVerifyOutput::failure(format!(
                "HOST_APPROVAL_REQUIRED: Verification blocked ({reason}). {}",
                approval_guidance(self.host_profile().kind)
            ));
        }
        let timeout = req.deadline.saturating_duration_since(Instant::now());
        let detect = async {
            match runtime {
                Runtime::Bash => match detect_bash(false, timeout, cancel.clone()).await {
                    Ok(info) => Ok((info.path.clone(), Some(info), false)),
                    Err(DetectError::NotFound { .. }) if req.runtime.is_none() => {
                        std::env::var_os("SystemRoot")
                            .map(|root| {
                                (
                                    PathBuf::from(root).join("System32").join("cmd.exe"),
                                    None,
                                    true,
                                )
                            })
                            .ok_or_else(|| {
                                InlineVerifyOutput::failure(
                                    "SystemRoot is unavailable for cmd.exe fallback",
                                )
                            })
                    }
                    Err(e) => Err(detection_failure(e)),
                },
                Runtime::Pwsh => detect_pwsh(false, timeout, cancel.clone())
                    .await
                    .map(|path| (path, None, false))
                    .map_err(detection_failure),
                Runtime::Python => detect_python(false, timeout, cancel.clone())
                    .await
                    .map(|path| (path, None, false))
                    .map_err(detection_failure),
                Runtime::Native => Err(InlineVerifyOutput::failure("Native argv requires exec.")),
            }
        };
        let (executable, bash, cmd_fallback) = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return InlineVerifyOutput::stopped(KillReason::Shutdown),
            () = cancel.cancelled() => return InlineVerifyOutput::stopped(KillReason::Kill),
            () = tokio::time::sleep_until(deadline) => return InlineVerifyOutput::stopped(KillReason::Timeout),
            result = detect => match result {
                Ok(resolved) => resolved,
                Err(failure) => return failure,
            }
        };
        let known_python_dir = match runtime {
            Runtime::Python => executable.parent().map(std::path::Path::to_path_buf),
            Runtime::Bash | Runtime::Pwsh | Runtime::Native => {
                let probe_budget = req
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(500));
                super::admission::probe_real_python_dir_for_env(
                    probe_budget,
                    &cancel,
                    &self.shutdown,
                )
                .await
            }
        };
        if self.shutdown.is_cancelled() {
            return InlineVerifyOutput::stopped(KillReason::Shutdown);
        }
        if cancel.is_cancelled() {
            return InlineVerifyOutput::stopped(KillReason::Kill);
        }
        let built = build_child_env(bash.as_ref(), known_python_dir.as_deref(), bash.is_some());
        let failure_hints = FailureHintSettings::new(self.host_profile().kind, &built);
        let mut env = built.vars;
        sanitize_inline_verify_env(&mut env);
        let limits = preview_limits(req.capture_bytes.clamp(1, MAX_INLINE_VERIFY_STREAM_BYTES));
        let stdout = preview_channel(limits);
        let stderr = preview_channel(limits);
        let audit_id = new_audit_id();
        let cwd = req.cwd.to_string_lossy().into_owned();
        let mut audit = build_exec_audit(&audit_id, runtime, Some(&cwd), &req.command, "start");
        audit.tool = Some(audit_tool.into());
        if cmd_fallback {
            audit.shell = Some("cmd".into());
        }
        let launch = LaunchRequest {
            runtime,
            executable,
            command: req.command.clone(),
            cwd: req.cwd,
            extra_env: Vec::new(),
            env,
            stdin: None,
            login: false,
            options: ExecOptions {
                strip_ansi: Some(false),
                ..ExecOptions::default()
            },
            reachable_exits: self.effective_exits(req.foreground_wait_ms.is_none()),
            spill_dir: self.spill_dir.clone(),
            stdout_tap: Some(stdout.capture_tap(self.stdout_tap.clone())),
            stderr_tap: Some(stderr.capture_tap(self.stderr_tap.clone())),
        };
        if Instant::now() >= req.deadline {
            return InlineVerifyOutput::stopped(KillReason::Timeout);
        }
        if self.shutdown.is_cancelled() || cancel.is_cancelled() {
            return InlineVerifyOutput::stopped(if self.shutdown.is_cancelled() {
                KillReason::Shutdown
            } else {
                KillReason::Kill
            });
        }
        ensure_server_job_attached();
        let process = launch_with_interpreter(launch, cmd_fallback, None, failure_hints);
        let handle = match process.await {
            Ok(handle) => handle,
            Err(error) => {
                audit.phase = Some("error".into());
                audit.error_code = Some(error.code.as_str().into());
                spawn_session_audit(&self.audit_target, audit);
                return InlineVerifyOutput::failure(error.to_string());
            }
        };
        let tracked = self.tracked_handles.register_in_flight(Arc::clone(&handle));
        let _verify_tracked = VerifyTrackedGuard::enter(&self.verify_tracked_in_flight);
        audit.pid = Some(handle.pid());
        spawn_session_audit(&self.audit_target, audit.clone());

        // Ownership moves to the registry before the foreground tracking slot is released.
        // If the background quota is full, keep waiting on the original process and deadline.
        let foreground_wait = req.foreground_wait_ms.map(Duration::from_millis);
        let handoff_at = foreground_wait.map(|wait| tokio::time::Instant::now() + wait);
        let mut registration = foreground_wait.map(|_| JobRegistration {
            mode: JobMode::Background,
            audit_id: Some(audit_id.clone()),
            runtime,
            command: req.command,
            cwd: cwd.clone(),
            handle: Arc::clone(&handle),
            requested_timeout_ms: handle.elapsed_ms()
                + req
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64,
            queued_ms: 0,
            warnings: Vec::new(),
            spawn_error: None,
        });
        let reason = loop {
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => break Some(KillReason::Shutdown),
                () = cancel.cancelled() => break Some(KillReason::Kill),
                _ = handle.wait_settled() => break None,
                () = tokio::time::sleep_until(deadline) => break Some(KillReason::Timeout),
                () = tokio::time::sleep_until(handoff_at.unwrap_or(deadline)), if registration.is_some() => {
                    let remaining = req.deadline.saturating_duration_since(Instant::now());
                    if remaining.as_millis() == 0 {
                        break Some(KillReason::Timeout);
                    }
                    let reg = registration.take().expect("handoff branch has a registration");
                    let foreground = self.in_flight_count().saturating_sub(1);
                    if let Ok(job) = self.jobs.register_job_with_foreground_active(reg, foreground) {
                        job.set_default_verify_compact(crate::exec::VerifyCompact::Always);
                        handle.arm_timeout(remaining);
                        if self.tracked_handles.remove_in_flight(tracked) {
                            let _ = handle.stop(KillReason::Shutdown, 0).await;
                            if job.is_running() {
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(EXIT_DRAIN_HARD_CAP_MS + KILL_GRACE_MS),
                                    job.wait_finished(),
                                )
                                .await;
                            }
                            self.jobs.discard_job(&job.job_id);
                            return InlineVerifyOutput::stopped(KillReason::Shutdown);
                        }
                        audit.phase = Some("handoff".into());
                        audit.ts = AuditRecord::now_utc().ts;
                        audit.reason = Some(crate::audit::FOREGROUND_WAIT_ELAPSED.into());
                        audit.duration_ms = Some(handle.elapsed_ms());
                        audit.job_id = Some(job.job_id.clone());
                        spawn_session_audit(&self.audit_target, audit);
                        return InlineVerifyOutput { job_id: Some(job.job_id.clone()), ..Default::default() };
                    }
                }
            }
        };
        let mut error = None;
        let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        if reason.is_some() || handle.has_live_descendants() {
            // TerminateJobObject initiates asynchronous termination. The direct shell can settle
            // while Windows still exposes an owned descendant as alive.
            let members: Vec<(u32, Option<u64>)> = handle
                .command_job()
                .and_then(|job| job.job_pids().ok())
                .unwrap_or_default()
                .into_iter()
                .map(|pid| (pid, crate::win32::process_creation_time_100ns(pid)))
                .collect();
            let stop = handle.stop(reason.unwrap_or(KillReason::Kill), 0).await;
            if stop.kill_failed {
                error = Some(stop.hint.unwrap_or_else(|| {
                    "Could not confirm verification process tree cleanup".into()
                }));
            } else {
                while handle.has_live_descendants()
                    || members.iter().copied().any(|(pid, created)| match created {
                        Some(ts) => crate::win32::is_same_process_alive(pid, ts),
                        None => crate::win32::is_pid_alive(pid),
                    })
                {
                    if tokio::time::Instant::now() >= cleanup_deadline {
                        error = Some("Verification process tree did not finish terminating".into());
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        }
        let snapshot = if error.is_some() {
            handle.snapshot()
        } else {
            tokio::time::timeout_at(cleanup_deadline, handle.wait_settled())
                .await
                .ok()
        };
        let tree = handle.has_live_descendants().then(|| Arc::clone(&handle));
        self.tracked_handles
            .finish_in_flight(tracked, tree, &self.shutdown)
            .await;

        if snapshot.is_none() && error.is_none() {
            error = Some("Verification process did not settle after termination".into());
        }
        let exit_code = snapshot.as_ref().map(|snap| snap.exit_code);
        let killed_by = reason.or(snapshot.and_then(|snap| snap.killed_by));
        let timed_out = killed_by == Some(KillReason::Timeout);
        if killed_by.is_some() && !timed_out && error.is_none() {
            error = Some("Verification cancelled".into());
        }
        audit.phase = Some("finish".into());
        audit.ts = AuditRecord::now_utc().ts;
        audit.duration_ms = Some(handle.elapsed_ms());
        audit.exit_code = exit_code;
        audit.reason = killed_by.map(|r| r.to_string());
        spawn_session_audit(&self.audit_target, audit);

        let (stdout, stdout_truncated) = capture_verify_preview(&stdout, limits, decode);
        let (stderr, stderr_truncated) = capture_verify_preview(&stderr, limits, decode);
        let pending_log = if req.retain_log {
            Some(PendingRetainedLog {
                jobs: Arc::clone(&self.jobs),
                registration: Some(RetainedLogRegistration {
                    audit_id: Some(audit_id),
                    runtime,
                    cwd,
                    merge_stderr: false,
                    stdout: handle.stdout().clone(),
                    stderr: handle.stderr().clone(),
                    exit_code: exit_code.unwrap_or(-1),
                    failed: error.is_some() || killed_by.is_some() || exit_code != Some(0),
                    timed_out,
                    killed_by,
                }),
            })
        } else {
            handle.stdout().remove_spill_file();
            handle.stderr().remove_spill_file();
            None
        };
        InlineVerifyOutput {
            job_id: None,
            stdout,
            stderr,
            exit_code,
            scrubbed_env_count: exit_code
                .filter(|_| killed_by.is_none())
                .and_then(|code| failure_hints.scrubbed_count(code)),
            timed_out,
            killed_by,
            pending_log,
            capture_truncated: stdout_truncated
                || stderr_truncated
                || !handle.stdout().reached_eof()
                || !handle.stderr().reached_eof(),
            error,
        }
    }
}

#[cfg(test)]
#[path = "inline_verify_capture_tests.rs"]
mod capture_tests;

#[cfg(test)]
mod ipc_env_tests {
    use super::*;
    use crate::jobs::AuditTarget;
    use crate::session::ExecutionServiceConfig;
    use uuid::Uuid;

    #[test]
    fn sanitize_inline_verify_env_strips_ipc_vars_case_insensitively_and_sets_no_ipc() {
        let mut env = vec![
            ("PATH".to_owned(), r"C:\Windows\System32".to_owned()),
            (
                "AGYRS_IPC_ENDPOINT".to_owned(),
                r"\\.\pipe\agyrs-ipc-1".to_owned(),
            ),
            ("agyrs_ipc_token".to_owned(), "secret-tok".to_owned()),
            ("AGYRS_NO_IPC".to_owned(), "0".to_owned()),
            ("agyrs_no_ipc".to_owned(), "false".to_owned()),
        ];
        sanitize_inline_verify_env(&mut env);

        assert!(!env.iter().any(|(k, _)| {
            k.eq_ignore_ascii_case("AGYRS_IPC_ENDPOINT")
                || k.eq_ignore_ascii_case("AGYRS_IPC_TOKEN")
        }));
        let no_ipc: Vec<&str> = env
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("AGYRS_NO_IPC"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(no_ipc, vec!["1"]);
        assert!(
            env.iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("CI") && v == "1")
        );
    }

    #[tokio::test]
    async fn inline_verify_child_process_receives_no_ipc_and_no_endpoint_or_token() {
        let dir = std::env::temp_dir().join(format!("agyrs-verify-ipc-env-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let svc = ExecutionService::with_config(ExecutionServiceConfig {
            audit_target: AuditTarget::Disabled,
            reachable_exits: Some(ReachableExits::cli_only()),
            ..Default::default()
        });
        let req = InlineVerifyRequest {
            runtime: None,
            foreground_wait_ms: None,
            command: if detect_bash(false, Duration::from_secs(3), CancellationToken::new())
                .await
                .is_ok()
            {
                "printf 'NO_IPC=%s EP=%s TOK=%s' \"$AGYRS_NO_IPC\" \"${AGYRS_IPC_ENDPOINT:-unset}\" \"${AGYRS_IPC_TOKEN:-unset}\"".to_owned()
            } else {
                "echo NO_IPC=%AGYRS_NO_IPC% EP=%AGYRS_IPC_ENDPOINT% TOK=%AGYRS_IPC_TOKEN%"
                    .to_owned()
            },
            cwd: dir.clone(),
            deadline: Instant::now() + Duration::from_secs(15),
            capture_bytes: 512,
            retain_log: false,
        };
        let out = svc
            .execute_inline_verify(req, CancellationToken::new())
            .await;
        assert_eq!(out.exit_code, Some(0), "{out:?}");
        let trimmed = out.stdout.trim();
        assert!(
            trimmed.contains("NO_IPC=1"),
            "expected AGYRS_NO_IPC=1 in child env, got: {trimmed:?}"
        );
        assert!(
            !trimmed.contains(r"\\.\pipe\"),
            "unexpected IPC pipe leaked into child env: {trimmed:?}"
        );
        if trimmed.contains("EP=") {
            assert!(
                trimmed.contains("EP=unset") || trimmed.contains("EP=%AGYRS_IPC_ENDPOINT%"),
                "unexpected AGYRS_IPC_ENDPOINT in child env: {trimmed:?}"
            );
            assert!(
                trimmed.contains("TOK=unset") || trimmed.contains("TOK=%AGYRS_IPC_TOKEN%"),
                "unexpected AGYRS_IPC_TOKEN in child env: {trimmed:?}"
            );
        }
        svc.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
#[path = "inline_verify_tests.rs"]
mod tests;
