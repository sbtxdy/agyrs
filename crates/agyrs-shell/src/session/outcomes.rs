//! Strong-typed Tier 5 session outcome payloads (`ExecOutcome`, `BackgroundStartedOutcome`,
//! and `BatchOutcome`) serialized to canonical MCP/CLI JSON.

use crate::exec::{KillReason, LaunchError, ProcessHandle};
use crate::jobs::StreamPair;
use crate::shared::error_code::ErrorCode;
use serde::Serialize;
use serde_json::{Map, Value};

/// Byte overlap ranges `[from, to)` between head and tail previews, consumed and stripped
/// by [`crate::shared::present::apply_preview_overlap`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PreviewOverlap {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<[usize; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<[usize; 2]>,
}

impl PreviewOverlap {
    pub fn is_empty(&self) -> bool {
        self.stdout.is_none() && self.stderr.is_none()
    }

    pub fn into_option(self) -> Option<Self> {
        if self.is_empty() { None } else { Some(self) }
    }
}

/// Canonical typed execution outcome for foreground completions, handoffs, and admission/runtime
/// failures. Always-present diagnostic fields serialize with exact wire defaults (including `null`
/// for absent spill paths / `killed_by` / handoff `exit_code`) so `compact: false` stays lossless
/// while `shared::present` strips inactive defaults in compact mode.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ExecOutcome {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub still_running: bool,
    pub truncated: bool,
    pub stdout_spill_path: Option<String>,
    pub stderr_spill_path: Option<String>,
    pub spill_bytes: u64,
    pub spill_truncated: bool,
    pub duration_ms: u64,
    pub killed_by: Option<KillReason>,
    pub kill_failed: bool,
    pub timeout_ms: u64,
    pub queued_ms: u64,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_record: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omitted: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrubbed_env_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_tail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spill_error: Option<StreamPair<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_lines_skipped: Option<StreamPair<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_output_age_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interactive_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(rename = "previewOverlap", skip_serializing_if = "Option::is_none")]
    pub preview_overlap: Option<PreviewOverlap>,
}

impl ExecOutcome {
    /// Canonical empty/failure baseline (`exit_code: -1`).
    pub fn base_failure() -> Self {
        Self {
            exit_code: Some(-1),
            ..Self::default()
        }
    }

    /// Populate spill paths, total spill bytes, and log truncation state from `handle`.
    pub(crate) fn populate_spill_stats(&mut self, handle: &ProcessHandle) {
        self.stdout_spill_path = handle
            .stdout()
            .spill_path()
            .map(|p| p.to_string_lossy().into_owned());
        self.stderr_spill_path = handle
            .stderr()
            .spill_path()
            .map(|p| p.to_string_lossy().into_owned());
        self.spill_bytes = handle
            .stdout()
            .spill_bytes()
            .saturating_add(handle.stderr().spill_bytes());
        self.spill_truncated = handle.stdout().log_truncated() || handle.stderr().log_truncated();
    }

    pub(crate) fn failure(code: ErrorCode, hint: impl Into<String>) -> Self {
        Self {
            error_code: Some(code),
            hint: Some(hint.into()),
            ..Self::base_failure()
        }
    }

    pub(crate) fn server_closed(audit_id: &str, hint: impl Into<String>) -> Self {
        Self::failure(ErrorCode::ServerClosed, hint).with_audit_id(audit_id)
    }

    pub(crate) fn cancelled_before_start(audit_id: &str) -> Self {
        Self::failure(
            ErrorCode::ExecCancelled,
            "The request was cancelled before the command started. Nothing was started.",
        )
        .with_audit_id(audit_id)
    }

    pub(crate) fn invalid_cwd(
        audit_id: &str,
        cwd: impl Into<String>,
        message: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            cwd: Some(cwd.into()),
            stderr: message.into(),
            ..Self::failure(ErrorCode::InvalidCwd, hint).with_audit_id(audit_id)
        }
    }

    pub(crate) fn launch_error(audit_id: &str, err: LaunchError) -> Self {
        Self {
            error_code: Some(err.code),
            stderr: err.message,
            hint: err.hint,
            audit_id: Some(audit_id.to_string()),
            ..Self::base_failure()
        }
    }

    pub(crate) fn queue_timeout(
        audit_id: &str,
        duration_ms: u64,
        queued_ms: u64,
        timeout_ms: u64,
        warnings: &[String],
        hint: impl Into<String>,
    ) -> Self {
        Self {
            timed_out: true,
            why: Some("queue".to_string()),
            duration_ms,
            queued_ms,
            timeout_ms,
            warnings: warnings.to_vec(),
            ..Self::failure(ErrorCode::ExecQueueTimeout, hint).with_audit_id(audit_id)
        }
    }

    pub(crate) fn with_audit_id(mut self, audit_id: impl Into<String>) -> Self {
        self.audit_id = Some(audit_id.into());
        self
    }

    pub(crate) fn with_stderr(mut self, stderr: impl Into<String>) -> Self {
        self.stderr = stderr.into();
        self
    }

    pub(crate) fn with_timing(mut self, duration_ms: u64, queued_ms: u64, timeout_ms: u64) -> Self {
        self.duration_ms = duration_ms;
        self.queued_ms = queued_ms;
        self.timeout_ms = timeout_ms;
        self
    }

    /// Returns `true` for a clean zero-exit completion with no error, timeout, handoff,
    /// kill failure, or `not_started` status.
    pub fn is_clean_success(&self) -> bool {
        self.exit_code == Some(0)
            && self.error_code.is_none()
            && !self.timed_out
            && !self.still_running
            && !self.kill_failed
            && self.job_id.is_none()
            && self.status.as_deref() != Some("not_started")
    }

    pub fn into_value(self) -> Value {
        serde_json::to_value(self).expect("ExecOutcome serialization is infallible")
    }

    pub fn into_map(self) -> Map<String, Value> {
        match self.into_value() {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }
}

/// Immediate response returned by `job_start` when no `ready` wait is requested.
#[derive(Debug, Clone, Serialize)]
pub struct BackgroundStartedOutcome {
    pub job_id: String,
    pub status: &'static str,
    pub still_running: bool,
    pub pid: u32,
    pub started_at: String,
    pub timeout_ms: u64,
    pub queued_ms: u64,
    pub command: String,
    pub shell: &'static str,
    pub cwd: String,
    pub audit_id: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl BackgroundStartedOutcome {
    pub fn into_value(self) -> Value {
        serde_json::to_value(self).expect("BackgroundStartedOutcome serialization is infallible")
    }
}

/// Summary row for a handed-off item inside `exec_batch.handoff_summary`.
#[derive(Debug, Clone, Serialize)]
pub struct BatchHandoffRow {
    pub index: usize,
    pub job_id: String,
}

/// Summary row for an undispatched item inside `exec_batch.not_started_summary`.
#[derive(Debug, Clone, Serialize)]
pub struct BatchNotStartedRow {
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// Bounded summary row for a failed item inside `exec_batch.failure_summary`.
#[derive(Debug, Clone, Serialize)]
pub struct BatchFailureRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

/// Retained-log index row inside `exec_batch.success_log_summary`.
#[derive(Debug, Clone, Serialize)]
pub struct BatchSuccessLogRow {
    pub index: usize,
    pub log_id: String,
}

/// Undispatched item body placed in `exec_batch.results[]`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BatchNotStartedItem {
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub status: &'static str,
    pub error_code: ErrorCode,
    pub hint: &'static str,
}

impl BatchNotStartedItem {
    pub fn into_value(self) -> Value {
        serde_json::to_value(self).expect("BatchNotStartedItem serialization is infallible")
    }
}

/// Top-level response envelope returned by `exec_batch`.
#[derive(Debug, Clone, Serialize)]
pub struct BatchOutcome {
    pub ok: bool,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub handed_off: usize,
    pub not_started: usize,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub handoff_summary: Vec<BatchHandoffRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_started_summary: Vec<BatchNotStartedRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failure_summary: Vec<BatchFailureRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub success_log_summary: Vec<BatchSuccessLogRow>,
    pub results: Vec<Value>,
}

impl BatchOutcome {
    pub fn into_value(self) -> Value {
        serde_json::to_value(self).expect("BatchOutcome serialization is infallible")
    }
}
