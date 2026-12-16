//! Canonical machine-readable error codes returned in MCP/CLI JSON payloads.

use serde::{Deserialize, Serialize};
use std::fmt;

macro_rules! define_error_codes {
    ($($variant:ident => $code:literal),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        pub enum ErrorCode {
            $($variant,)*
        }

        impl ErrorCode {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $code,)*
                }
            }

            pub fn from_code_str(code: &str) -> Option<Self> {
                match code {
                    $($code => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

define_error_codes! {
    BashNotFound => "BASH_NOT_FOUND",
    PwshNotFound => "PWSH_NOT_FOUND",
    PythonNotFound => "PYTHON_NOT_FOUND",
    PwshProbeFailed => "PWSH_PROBE_FAILED",
    BashProbeFailed => "BASH_PROBE_FAILED",
    ProgramNotFound => "PROGRAM_NOT_FOUND",
    PwshDetectionTimeout => "PWSH_DETECTION_TIMEOUT",
    PythonDetectionTimeout => "PYTHON_DETECTION_TIMEOUT",
    BashDetectionTimeout => "BASH_DETECTION_TIMEOUT",
    InvalidCwd => "INVALID_CWD",
    CwdProbeTimeout => "CWD_PROBE_TIMEOUT",
    CwdRequired => "CWD_REQUIRED",
    SpawnFailed => "SPAWN_FAILED",
    BatchFailFast => "BATCH_FAIL_FAST",
    BatchDepFailed => "BATCH_DEP_FAILED",
    BatchDeadline => "BATCH_DEADLINE",
    ExecFailed => "EXEC_FAILED",
    ExecQueueTimeout => "EXEC_QUEUE_TIMEOUT",
    ExecCancelled => "EXEC_CANCELLED",
    TooManyJobs => "TOO_MANY_JOBS",
    ProcessReadyTimeout => "PROCESS_READY_TIMEOUT",
    JobNotFound => "JOB_NOT_FOUND",
    JobNotInteractive => "JOB_NOT_INTERACTIVE",
    JobStdinClosed => "JOB_STDIN_CLOSED",
    JobWriteTimeout => "JOB_WRITE_TIMEOUT",
    JobWriteQueueFull => "JOB_WRITE_QUEUE_FULL",
    JobWriteFailed => "JOB_WRITE_FAILED",
    LogNotFound => "LOG_NOT_FOUND",
    ServerClosed => "SERVER_CLOSED",
    Cancelled => "CANCELLED",
    FileLockQueryFailed => "FILE_LOCK_QUERY_FAILED",
    HostApprovalRequired => "HOST_APPROVAL_REQUIRED",
}

/// A mixed batch may already have run commands. Classify all rows together,
/// before paging, so a page of denials cannot invite replay of the whole batch.
pub(crate) fn all_batch_items_rejected(rows: &[serde_json::Value]) -> bool {
    !rows.is_empty()
        && rows.iter().all(|row| {
            matches!(
                row["error_code"]
                    .as_str()
                    .and_then(ErrorCode::from_code_str),
                Some(ErrorCode::JobNotFound | ErrorCode::HostApprovalRequired)
            )
        })
}

impl ErrorCode {
    /// Returns `true` when this error code represents a tool-level failure (`isError: true`)
    /// rather than a batch sub-item status, readiness wait timeout, or advisory diagnostic.
    pub const fn is_tool_level_error(self) -> bool {
        match self {
            Self::JobNotFound
            | Self::JobNotInteractive
            | Self::JobStdinClosed
            | Self::JobWriteTimeout
            | Self::JobWriteQueueFull
            | Self::JobWriteFailed
            | Self::LogNotFound
            | Self::CwdRequired
            | Self::InvalidCwd
            | Self::CwdProbeTimeout
            | Self::BashNotFound
            | Self::PwshNotFound
            | Self::PythonNotFound
            | Self::PwshProbeFailed
            | Self::BashProbeFailed
            | Self::ProgramNotFound
            | Self::PwshDetectionTimeout
            | Self::PythonDetectionTimeout
            | Self::BashDetectionTimeout
            | Self::SpawnFailed
            | Self::ExecFailed
            | Self::ExecQueueTimeout
            | Self::ExecCancelled
            | Self::TooManyJobs
            | Self::ServerClosed
            | Self::HostApprovalRequired => true,
            Self::BatchFailFast
            | Self::BatchDepFailed
            | Self::BatchDeadline
            | Self::ProcessReadyTimeout
            | Self::Cancelled
            | Self::FileLockQueryFailed => false,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_as_screaming_snake_case() {
        let s = serde_json::to_string(&ErrorCode::BashNotFound).unwrap();
        assert_eq!(s, "\"BASH_NOT_FOUND\"");
        assert_eq!(ErrorCode::InvalidCwd.as_str(), "INVALID_CWD");
    }
}
