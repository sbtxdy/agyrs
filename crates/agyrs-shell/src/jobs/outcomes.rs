//! Strong-typed Tier 4 job and log outcome payloads serialized to canonical MCP/CLI JSON.

use crate::exec::KillReason;
use crate::jobs::read::ReadJobRequest;
use crate::jobs::registry::JobRegistry;
use crate::jobs::service::unknown_job_hint;
use crate::shared::error_code::ErrorCode;
use serde::Serialize;
use serde_json::{Map, Value};

/// Per-stream optional diagnostic map (`{ "stdout": ..., "stderr": ... }`), omitting absent streams.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StreamPair<T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<T>,
}

impl<T> StreamPair<T> {
    pub fn is_empty(&self) -> bool {
        self.stdout.is_none() && self.stderr.is_none()
    }

    pub fn set(&mut self, stream: &str, value: T) {
        if stream == "stdout" {
            self.stdout = Some(value);
        } else if stream == "stderr" {
            self.stderr = Some(value);
        }
    }

    pub fn into_option(self) -> Option<Self> {
        if self.is_empty() { None } else { Some(self) }
    }
}

/// Typed missing-handle response shared by `log_read`, `job_wait`, and `job_kill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum MissingHandleOutcome {
    LogNotFound {
        error_code: ErrorCode,
        log_id: String,
        hint: String,
    },
    JobNotFound {
        error_code: ErrorCode,
        job_id: String,
        // Legacy clients expect still_running. A missing handle conveys no exit observation.
        status_known: bool,
        still_running: bool,
        hint: String,
    },
}

impl MissingHandleOutcome {
    pub fn log_not_found(log_id: impl Into<String>, hint: impl Into<String>) -> Self {
        Self::LogNotFound {
            error_code: ErrorCode::LogNotFound,
            log_id: log_id.into(),
            hint: hint.into(),
        }
    }

    pub fn job_not_found(job_id: impl Into<String>, hint: impl Into<String>) -> Self {
        Self::JobNotFound {
            error_code: ErrorCode::JobNotFound,
            job_id: job_id.into(),
            status_known: false,
            still_running: false,
            hint: hint.into(),
        }
    }

    pub fn into_value(self) -> Value {
        serde_json::to_value(self).expect("MissingHandleOutcome serialization is infallible")
    }
}

pub(super) fn missing_handle_payload(req: &ReadJobRequest, registry: &JobRegistry) -> Value {
    if let Some(ref log_id) = req.log_id {
        let wrong_kind = registry.get_job(log_id).is_some() || log_id.starts_with("job-");
        let hint = if wrong_kind {
            format!(
                "This ID is a job_id, not a log_id. Use log_read {{\"job_id\":{}}} instead.",
                serde_json::to_string(log_id).unwrap_or_else(|_| "\"\"".to_string())
            )
        } else if let Some((stdout, stderr)) = registry.evicted_log_bytes(log_id) {
            format!(
                "Evicted by session retention limits; stdout bytes [0, {stdout}) and stderr bytes [0, {stderr}) are no longer available."
            )
        } else {
            "The log handle is unknown or expired in this session. No byte ranges remain available."
                .to_string()
        };
        return MissingHandleOutcome::log_not_found(log_id, hint).into_value();
    }
    let job_id = req.job_id.as_deref().unwrap_or("");
    let wrong_kind = registry.get_log(job_id).is_some() || job_id.starts_with("log-");
    let hint = if wrong_kind && !registry.limits().reachable_exits.log_read {
        "This is a foreground log_id. Use a background job_id on the original MCP connection."
            .to_owned()
    } else if wrong_kind {
        format!(
            "This ID is a foreground log_id, not a job_id. Use log_read {{\"log_id\":{}}} instead.",
            serde_json::to_string(job_id).unwrap_or_else(|_| "\"\"".to_string())
        )
    } else {
        unknown_job_hint(registry).to_string()
    };
    MissingHandleOutcome::job_not_found(job_id, hint).into_value()
}

/// Typed metadata header for a job snapshot payload before channel metrics are attached.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct JobMetadataPayload<'a> {
    pub job_id: &'a str,
    pub status: &'static str,
    pub still_running: bool,
    pub mode: &'static str,
    pub shell: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<&'a str>,
    pub cwd: &'a str,
    pub pid: u32,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'a str>,
    pub timed_out: bool,
    pub killed_by: Option<KillReason>,
    pub kill_failed: bool,
    pub timeout_ms: u64,
    pub audit_id: Option<&'a str>,
    #[serde(skip_serializing_if = "slice_is_empty")]
    pub warnings: &'a [String],
}

fn slice_is_empty(v: &&[String]) -> bool {
    v.is_empty()
}

pub(crate) fn to_json_map<T: Serialize>(value: &T) -> Map<String, Value> {
    match serde_json::to_value(value).expect("typed job outcome serialization is infallible") {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}
