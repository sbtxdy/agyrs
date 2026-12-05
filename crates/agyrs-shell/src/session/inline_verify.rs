//! Deadline-bound verification on an independent slot, sharing the session's job objects and log registry.

use crate::audit::AuditRecord;
use crate::env::{DetectError, build_child_env, detect_bash};
use crate::exec::{ExecOptions, KillReason, LaunchRequest, Runtime, launch_with_interpreter};
use crate::jobs::{JobRegistry, RetainedLogRegistration};
use crate::output::{ChannelConfig, OutputChannel, StreamEncoding, decode_bytes};
use crate::session::admission::{build_exec_audit, spawn_session_audit};
use crate::session::semaphore::AcquireError;
use crate::session::service::{ExecutionService, ensure_server_job_attached, new_audit_id};
use crate::shared::limits::MAX_INLINE_VERIFY_STREAM_BYTES;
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
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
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

fn preview_channel(cap: usize) -> OutputChannel {
    let head = if cap >= 4 { cap / 4 } else { cap };
    OutputChannel::with_config(ChannelConfig {
        memory_cap: head,
        tail_capacity: cap - head,
        spill_cap: 0,
        strip_ansi: false,
        ..ChannelConfig::default()
    })
}

type PreviewDecoder = fn(&[u8], bool, bool) -> String;

fn capture_text(channel: &OutputChannel, cap: usize, decode: PreviewDecoder) -> (String, bool) {
    let mut head = channel.memory_head();
    if channel.total_bytes() <= head.len() as u64 {
        return (decode(&head, false, false), false);
    }
    let (start, tail) = channel.tail_raw_with_offset(cap);
    if start <= head.len() as u64 {
        let overlap = head.len() - start as usize;
        head.extend_from_slice(&tail[overlap..]);
        return (decode(&head, false, false), false);
    }
    let skipped = start - head.len() as u64;
    let head = decode(&head, false, true);
    let tail = decode(&tail, true, false);
    (
        format!("{head}\n...[truncated {skipped} bytes]...\n{tail}"),
        true,
    )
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
        self.execute_inline_verify_with_decoder(req, cancel, |bytes, trim_start, _| {
            decode_bytes(bytes, StreamEncoding::Auto, !trim_start)
        })
        .await
    }

    /// Let the caller use its established byte-decoding policy for head/tail seams and legacy text.
    pub async fn execute_inline_verify_with_decoder(
        self: &Arc<Self>,
        req: InlineVerifyRequest,
        cancel: CancellationToken,
        decode: fn(&[u8], bool, bool) -> String,
    ) -> InlineVerifyOutput {
        self.execute_verification(req, cancel, decode, "apply_edits.verify")
            .await
    }

    /// Run a standalone CLI verification with its own audit source and the same process owner.
    pub async fn execute_standalone_verify_with_decoder(
        self: &Arc<Self>,
        req: InlineVerifyRequest,
        cancel: CancellationToken,
        decode: fn(&[u8], bool, bool) -> String,
    ) -> InlineVerifyOutput {
        self.execute_verification(req, cancel, decode, "verify")
            .await
    }

    async fn execute_verification(
        self: &Arc<Self>,
        req: InlineVerifyRequest,
        cancel: CancellationToken,
        decode: PreviewDecoder,
        audit_tool: &'static str,
    ) -> InlineVerifyOutput {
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
        decode: PreviewDecoder,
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
        let bash = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return InlineVerifyOutput::stopped(KillReason::Shutdown),
            () = cancel.cancelled() => return InlineVerifyOutput::stopped(KillReason::Kill),
            () = tokio::time::sleep_until(deadline) => return InlineVerifyOutput::stopped(KillReason::Timeout),
            result = detect_bash(false, req.deadline.saturating_duration_since(Instant::now()), cancel.clone()) => match result {
                Ok(bash) => Some(bash),
                Err(DetectError::NotFound { .. }) => None,
                Err(DetectError::Timeout { .. }) => return InlineVerifyOutput::stopped(KillReason::Timeout),
                Err(DetectError::Cancelled) => return InlineVerifyOutput::stopped(KillReason::Kill),
            },
        };
        let executable = match &bash {
            Some(detection) => detection.path.clone(),
            None => match std::env::var_os("SystemRoot") {
                Some(root) => PathBuf::from(root).join("System32").join("cmd.exe"),
                None => {
                    return InlineVerifyOutput::failure(
                        "SystemRoot is unavailable for cmd.exe fallback",
                    );
                }
            },
        };
        let mut env = build_child_env(bash.as_ref(), None, bash.is_some()).vars;
        if !env.iter().any(|(key, _)| key.eq_ignore_ascii_case("CI")) {
            env.push(("CI".to_owned(), "1".to_owned()));
        }
        let cap = req.capture_bytes.clamp(1, MAX_INLINE_VERIFY_STREAM_BYTES);
        let stdout = preview_channel(cap);
        let stderr = preview_channel(cap);
        let audit_id = new_audit_id();
        let cwd = req.cwd.to_string_lossy().into_owned();
        let mut audit =
            build_exec_audit(&audit_id, Runtime::Bash, Some(&cwd), &req.command, "start");
        audit.tool = Some(audit_tool.into());
        if bash.is_none() {
            audit.shell = Some("cmd".into());
        }
        let launch = LaunchRequest {
            runtime: Runtime::Bash,
            executable,
            command: req.command,
            cwd: req.cwd,
            wsl_context: None,
            env,
            stdin: None,
            login: false,
            options: ExecOptions {
                strip_ansi: Some(false),
                ..ExecOptions::default()
            },
            reachable_exits: ReachableExits::cli_only(),
            session_id: Some(self.session_id),
            session_close: Some(self.shutdown.clone()),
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
        let handle = match launch_with_interpreter(launch, bash.is_none()).await {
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

        let reason = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => Some(KillReason::Shutdown),
            () = cancel.cancelled() => Some(KillReason::Kill),
            _ = handle.wait_settled() => None,
            () = tokio::time::sleep_until(deadline) => Some(KillReason::Timeout),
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
            .finish_in_flight(tracked, tree, &self.shutdown);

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

        let (stdout, stdout_truncated) = capture_text(&stdout, cap, decode);
        let (stderr, stderr_truncated) = capture_text(&stderr, cap, decode);
        let pending_log = if req.retain_log {
            Some(PendingRetainedLog {
                jobs: Arc::clone(&self.jobs),
                registration: Some(RetainedLogRegistration {
                    audit_id: Some(audit_id),
                    runtime: Runtime::Bash,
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
            stdout,
            stderr,
            exit_code,
            timed_out,
            killed_by,
            pending_log,
            capture_truncated: stdout_truncated || stderr_truncated,
            error,
        }
    }
}

#[cfg(test)]
#[path = "inline_verify_tests.rs"]
mod tests;
