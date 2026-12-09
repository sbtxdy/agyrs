//! Strong-typed Tier 4 job and log outcome payloads serialized to canonical MCP/CLI JSON.

use crate::exec::KillReason;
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
            still_running: false,
            hint: hint.into(),
        }
    }

    pub fn into_value(self) -> Value {
        serde_json::to_value(self).expect("MissingHandleOutcome serialization is infallible")
    }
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
