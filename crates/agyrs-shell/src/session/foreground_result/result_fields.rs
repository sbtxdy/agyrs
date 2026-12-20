use crate::exec::ProcessHandle;
use crate::output::OutputChannel;
use crate::session::outcomes::ExecOutcome;
use serde_json::{Map, Value};

/// Canonical empty/failure base fields for foreground execution responses.
pub(crate) fn base_result_map() -> Map<String, Value> {
    ExecOutcome::base_failure().into_map()
}

pub(crate) fn active_streams(merge_stderr: bool) -> &'static [&'static str] {
    if merge_stderr {
        &["stdout"]
    } else {
        &["stdout", "stderr"]
    }
}

pub(crate) fn stream_channel<'a>(handle: &'a ProcessHandle, stream: &str) -> &'a OutputChannel {
    if stream == "stdout" {
        handle.stdout()
    } else {
        handle.stderr()
    }
}
