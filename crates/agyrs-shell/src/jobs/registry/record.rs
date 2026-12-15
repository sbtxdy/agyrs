//! Job and retained foreground log record types and lifecycle state accessors.

use super::JobRegistration;
use crate::exec::{ExitSnapshot, KillReason, ProcessHandle, Runtime};
use crate::output::OutputChannel;
use crate::shared::error_code::ErrorCode;
use jiff::Timestamp;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use tokio::sync::watch;

/// Execution ownership mode of a registered job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobMode {
    Foreground,
    Background,
}

impl JobMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Foreground => "foreground",
            Self::Background => "background",
        }
    }
}

impl fmt::Display for JobMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle status of a registered job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Running,
    Exited,
    Killed,
    Timeout,
}

impl JobStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Killed => "killed",
            Self::Timeout => "timeout",
        }
    }
}

impl fmt::Display for JobStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Consistent point-in-time snapshot of mutable lifecycle fields on [`JobRecord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobStateSnapshot {
    pub status: JobStatus,
    pub exit_code: Option<i32>,
    pub error_code: Option<ErrorCode>,
    pub timed_out: bool,
    pub killed_by: Option<KillReason>,
    pub kill_failed: bool,
    pub ended_at: Option<Timestamp>,
    pub duration_ms: u64,
    pub hint: Option<String>,
}

impl JobStateSnapshot {
    pub(crate) fn is_clean_success(&self) -> bool {
        self.exit_code == Some(0)
            && self.error_code.is_none()
            && !self.timed_out
            && self.killed_by.is_none()
            && !self.kill_failed
    }
}

#[derive(Debug, Clone)]
struct JobMutableState {
    status: JobStatus,
    exit_code: Option<i32>,
    error_code: Option<ErrorCode>,
    timed_out: bool,
    killed_by: Option<KillReason>,
    kill_failed: bool,
    ended_at: Option<Timestamp>,
    duration_ms: Option<u64>,
    hint: Option<String>,
}

/// Registered job wrapping a [`ProcessHandle`] and its observable lifecycle metadata.
///
/// Internal `parking_lot::Mutex` locks guard only tiny scalar fields and are NEVER held across `.await`.
pub struct JobRecord {
    pub(crate) verification: std::sync::OnceLock<serde_json::Value>,
    pub(super) failure_log: std::sync::OnceLock<Arc<RetainedLogRecord>>,
    pub job_id: String,
    pub seq: u64,
    pub mode: JobMode,
    pub audit_id: Option<String>,
    pub runtime: Runtime,
    pub command: String,
    pub cwd: String,
    pub handle: Arc<ProcessHandle>,
    pub requested_timeout_ms: u64,
    pub queued_ms: u64,
    pub warnings: Vec<String>,
    pub spawn_error: Option<(ErrorCode, String)>,
    pub retained_descendants: AtomicBool,
    pub evicted_control: AtomicBool,
    default_verify_compact: AtomicU8,
    state: Mutex<JobMutableState>,
    runtime_guards: Mutex<Vec<Arc<dyn Any + Send + Sync>>>,
    finished_tx: watch::Sender<bool>,
    finished_rx: watch::Receiver<bool>,
}

impl fmt::Debug for JobRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobRecord")
            .field("job_id", &self.job_id)
            .field("seq", &self.seq)
            .field("mode", &self.mode)
            .field("runtime", &self.runtime)
            .field("pid", &self.handle.pid())
            .field("status", &self.status())
            .field(
                "retained_descendants",
                &self.retained_descendants.load(Ordering::Acquire),
            )
            .field(
                "evicted_control",
                &self.evicted_control.load(Ordering::Acquire),
            )
            .finish()
    }
}

impl JobRecord {
    pub(super) fn new(job_id: String, seq: u64, reg: JobRegistration) -> Self {
        let (finished_tx, finished_rx) = watch::channel(false);
        Self {
            verification: std::sync::OnceLock::new(),
            failure_log: std::sync::OnceLock::new(),
            job_id,
            seq,
            mode: reg.mode,
            audit_id: reg.audit_id,
            runtime: reg.runtime,
            command: reg.command,
            cwd: reg.cwd,
            handle: reg.handle,
            requested_timeout_ms: reg.requested_timeout_ms,
            queued_ms: reg.queued_ms,
            warnings: reg.warnings,
            spawn_error: reg.spawn_error,
            retained_descendants: AtomicBool::new(false),
            evicted_control: AtomicBool::new(false),
            default_verify_compact: AtomicU8::new(0),
            state: Mutex::new(JobMutableState {
                status: JobStatus::Running,
                exit_code: None,
                error_code: None,
                timed_out: false,
                killed_by: None,
                kill_failed: false,
                ended_at: None,
                duration_ms: None,
                hint: None,
            }),
            runtime_guards: Mutex::new(Vec::new()),
            finished_tx,
            finished_rx,
        }
    }

    pub fn pid(&self) -> u32 {
        self.handle.pid()
    }

    pub fn started_at(&self) -> Timestamp {
        self.handle.started_at()
    }

    pub fn status(&self) -> JobStatus {
        self.state.lock().status
    }

    pub fn is_running(&self) -> bool {
        self.status() == JobStatus::Running
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.state.lock().exit_code
    }

    pub fn killed_by(&self) -> Option<KillReason> {
        self.state.lock().killed_by
    }

    /// Returns whether tree termination failed, inspecting the live handle before settlement.
    pub fn kill_failed(&self) -> bool {
        let st = self.state.lock();
        st.kill_failed || (st.status == JobStatus::Running && self.handle.kill_failed())
    }

    /// Effective timeout reported for this job: original caller lifetime when armed, or 0 when cleared.
    pub fn timeout_ms(&self) -> u64 {
        let active = self.handle.active_timeout_ms();
        if active == 0 {
            0
        } else if self.requested_timeout_ms > 0 {
            self.requested_timeout_ms
        } else {
            let req = self.handle.requested_timeout_ms();
            if req > 0 { req } else { active }
        }
    }

    /// True when a running job experienced an unconfirmed tree kill and no longer occupies a
    /// controlled running slot (still counted in `active_total` until it exits).
    pub fn kill_lost_control(&self) -> bool {
        self.is_running() && self.handle.kill_failed() && !self.handle.is_settled()
    }

    pub fn has_retained_descendants(&self) -> bool {
        self.retained_descendants.load(Ordering::Acquire)
    }

    pub fn is_evicted_control(&self) -> bool {
        self.evicted_control.load(Ordering::Acquire)
    }

    pub fn clear_retained_descendants(&self) {
        self.retained_descendants.store(false, Ordering::Release);
    }
    pub fn set_default_verify_compact(&self, policy: crate::exec::VerifyCompact) {
        self.default_verify_compact
            .store(policy as u8, Ordering::Release);
    }

    pub fn default_verify_compact(&self) -> crate::exec::VerifyCompact {
        use crate::exec::VerifyCompact;
        match self.default_verify_compact.load(Ordering::Acquire) {
            n if n == VerifyCompact::Always as u8 => VerifyCompact::Always,
            n if n == VerifyCompact::OnFail as u8 => VerifyCompact::OnFail,
            _ => VerifyCompact::Off,
        }
    }

    pub fn state_snapshot(&self) -> JobStateSnapshot {
        let st = self.state.lock();
        let kill_failed =
            st.kill_failed || (st.status == JobStatus::Running && self.handle.kill_failed());
        JobStateSnapshot {
            status: st.status,
            exit_code: st.exit_code,
            error_code: st.error_code,
            timed_out: st.timed_out,
            killed_by: st.killed_by,
            kill_failed,
            ended_at: st.ended_at,
            duration_ms: st.duration_ms.unwrap_or_else(|| self.handle.elapsed_ms()),
            hint: st.hint.clone(),
        }
    }

    /// This view shares the job's retention lifetime and never owns a second spill entry.
    pub(crate) fn failure_log_id(&self, state: &JobStateSnapshot) -> Option<&str> {
        let exit_code = state.exit_code?;
        let created_at = state.ended_at?;
        let stdout = self.handle.stdout();
        let stderr = self.handle.stderr();
        if self.mode != JobMode::Foreground
            || self.is_evicted_control()
            || state.is_clean_success()
            || (stdout.total_bytes() == 0 && stderr.total_bytes() == 0)
        {
            return None;
        }
        let log = self.failure_log.get_or_init(|| {
            Arc::new(RetainedLogRecord {
                log_id: super::new_log_id(),
                seq: self.seq,
                audit_id: self.audit_id.clone(),
                runtime: self.runtime,
                cwd: self.cwd.clone(),
                merge_stderr: self.handle.merge_stderr(),
                stdout: stdout.clone(),
                stderr: stderr.clone(),
                created_at,
                spill_bytes: stdout.spill_bytes().saturating_add(stderr.spill_bytes()),
                exit_code,
                failed: true,
                timed_out: state.timed_out,
                killed_by: state.killed_by,
            })
        });
        Some(&log.log_id)
    }

    /// Subscribe to finalization of this `JobRecord` (fires AFTER status, exit_code and hint update).
    pub fn subscribe_finished(&self) -> watch::Receiver<bool> {
        self.finished_rx.clone()
    }

    /// Wait until this `JobRecord` has finalized its terminal status.
    pub async fn wait_finished(&self) {
        let mut rx = self.finished_rx.clone();
        if *rx.borrow() {
            return;
        }
        let _ = rx.wait_for(|&done| done).await;
    }

    pub(super) fn apply_finish(
        &self,
        snapshot: &ExitSnapshot,
        status: JobStatus,
        error_code: Option<ErrorCode>,
        hint: Option<String>,
    ) -> bool {
        let mut st = self.state.lock();
        if st.status != JobStatus::Running {
            return false;
        }
        st.status = status;
        st.exit_code = Some(snapshot.exit_code);
        st.error_code = error_code;
        st.timed_out = snapshot.timed_out;
        st.killed_by = snapshot.killed_by;
        st.kill_failed = snapshot.kill_failed;
        st.ended_at = Some(snapshot.ended_at);
        st.duration_ms = Some(snapshot.duration_ms);
        st.hint = hint;
        true
    }

    /// Attach an RAII guard kept alive until this job reaches a terminal state.
    /// If the job has already settled, `guard` is dropped outside any lock without storing it.
    pub fn attach_runtime_guard(&self, guard: Arc<dyn Any + Send + Sync>) {
        let rejected = {
            let mut guards = self.runtime_guards.lock();
            if self.is_running() {
                guards.push(guard);
                None
            } else {
                Some(guard)
            }
        };
        drop(rejected);
    }

    pub(super) fn clear_runtime_guards(&self) {
        let drained = {
            let mut guards = self.runtime_guards.lock();
            std::mem::take(&mut *guards)
        };
        drop(drained);
    }

    pub(super) fn notify_finished(&self) {
        let _ = self.finished_tx.send(true);
    }
}

/// Read-only retained foreground log handle queryable via `log_read { log_id }`.
#[derive(Debug, Clone)]
pub struct RetainedLogRecord {
    pub log_id: String,
    pub seq: u64,
    pub audit_id: Option<String>,
    pub runtime: Runtime,
    pub cwd: String,
    pub merge_stderr: bool,
    pub stdout: OutputChannel,
    pub stderr: OutputChannel,
    pub created_at: Timestamp,
    pub spill_bytes: u64,
    pub exit_code: i32,
    pub failed: bool,
    pub timed_out: bool,
    pub killed_by: Option<KillReason>,
}
