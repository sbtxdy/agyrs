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
    WslNotFound => "WSL_NOT_FOUND",
    WslDistroNotFound => "WSL_DISTRO_NOT_FOUND",
    WslVersionUnsupported => "WSL_VERSION_UNSUPPORTED",
    WslBashNotFound => "WSL_BASH_NOT_FOUND",
    WslPythonNotFound => "WSL_PYTHON_NOT_FOUND",
    WslJobControlUnavailable => "WSL_JOB_CONTROL_UNAVAILABLE",
    WslMountUnsupported => "WSL_MOUNT_UNSUPPORTED",
    WslUnavailable => "WSL_UNAVAILABLE",
    WslDetectionTimeout => "WSL_DETECTION_TIMEOUT",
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
    LogNotFound => "LOG_NOT_FOUND",
    ServerClosed => "SERVER_CLOSED",
    Cancelled => "CANCELLED",
    FileLockQueryFailed => "FILE_LOCK_QUERY_FAILED",
    PathconvPrecheckLimit => "PATHCONV_PRECHECK_LIMIT",
    ProbeToolFailed => "PROBE_TOOL_FAILED",
    ProbeExitNonzero => "PROBE_EXIT_NONZERO",
    ProbeOutputMismatch => "PROBE_OUTPUT_MISMATCH",
    ProbeResponseFailed => "PROBE_RESPONSE_FAILED",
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
        assert_eq!(
            ErrorCode::WslJobControlUnavailable.as_str(),
            "WSL_JOB_CONTROL_UNAVAILABLE"
        );
    }
}
