//! Session-local writes to explicit interactive jobs. Input is never echoed
//! in receipts, command previews, hints or audit records.

use super::outcomes::MissingHandleOutcome;
use super::service::unknown_job_hint;
use super::{JobRecord, JobRegistry};
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{DEFAULT_JOB_WAIT_MS, MAX_JOB_WAIT_MS, MAX_STDIN_BYTES};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct WriteJobRequest {
    pub job_id: String,
    pub stdin: Option<String>,
    #[serde(default, deserialize_with = "crate::shared::deserialize_null_default")]
    pub close_stdin: bool,
    pub timeout_ms: Option<u64>,
}

impl WriteJobRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.job_id.trim().is_empty()
            || self.job_id.len() > 128
            || self.job_id.chars().any(char::is_control)
        {
            return Err("job_id must contain 1 to 128 bytes without control characters.".into());
        }
        let text = self.stdin.as_deref().unwrap_or_default();
        if text.is_empty() && !self.close_stdin {
            return Err("Provide non-empty stdin or set close_stdin to true.".into());
        }
        if text.len() > MAX_STDIN_BYTES {
            return Err("stdin exceeds 1 MiB of UTF-8.".into());
        }
        if self
            .timeout_ms
            .is_some_and(|ms| !(1..=MAX_JOB_WAIT_MS).contains(&ms))
        {
            return Err(format!(
                "timeout_ms must be between 1 and {MAX_JOB_WAIT_MS}."
            ));
        }
        Ok(())
    }
}

pub(crate) async fn write_job(
    req: &WriteJobRequest,
    registry: &JobRegistry,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Value {
    let Some(job) = registry.get_job(&req.job_id) else {
        let mut missing =
            MissingHandleOutcome::job_not_found(&req.job_id, unknown_job_hint(registry))
                .into_value();
        missing["bytes_written"] = json!(0);
        return missing;
    };
    let Some(writer) = job.handle.stdin_writer() else {
        return write_failure(&job, ErrorCode::JobNotInteractive, 0);
    };
    let result = writer
        .send(
            req.stdin.as_deref().unwrap_or_default(),
            req.close_stdin,
            req.timeout_ms.unwrap_or(DEFAULT_JOB_WAIT_MS),
            cancel,
            shutdown,
        )
        .await;
    match result {
        Ok(n) => json!({
            "job_id": job.job_id,
            "bytes_written": n,
            "stdin_closed": job.handle.stdin_closed(),
        }),
        Err((code, n)) => write_failure(&job, code, n),
    }
}

/// A partial write is irrevocable. Do not suggest replaying bytes that may
/// already have reached the program.
pub(crate) fn write_failure(job: &JobRecord, code: ErrorCode, written: usize) -> Value {
    let hint = match code {
        ErrorCode::JobNotInteractive => "This job was started without interactive stdin.",
        ErrorCode::JobStdinClosed => "The job is stopping, exited, or closed to further input.",
        ErrorCode::JobWriteTimeout => "The stdin write reached its time limit.",
        ErrorCode::ExecCancelled => "The stdin write was cancelled.",
        ErrorCode::ServerClosed => "The session ended during the stdin write.",
        _ => "The child stdin pipe failed.",
    };
    let mut receipt = json!({
        "job_id": job.job_id,
        "error_code": code,
        "hint": hint,
        "bytes_written": written,
        "stdin_closed": job.handle.stdin_closed().unwrap_or(true),
    });
    if written != 0 {
        receipt["partial"] = json!(true);
        receipt["hint"] = json!(format!(
            "{hint} Partial input was delivered. No more writes are accepted. Do not replay."
        ));
    }
    receipt
}
