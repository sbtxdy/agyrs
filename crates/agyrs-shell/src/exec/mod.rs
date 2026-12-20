//! Tier 3 multi-runtime process execution engine (`bash`, `pwsh`, `python`).

mod bash_process;
mod command_classifier;
mod direct_git;
mod direct_spawn;
mod failure_hint;
mod inputs;
mod native_process;
mod pathconv;
mod preflight;
mod process_handle;
mod runner;
mod runtimes;

pub use bash_process::{
    MAX_DIRECT_COMMAND_BYTES, MSYS_EXEC_ARGUMENT_BYTES, PreparedCommand, prepare_bash_spawn,
};
pub(crate) use command_classifier::parse_simple_command;
pub(crate) use direct_git::DirectGit;
pub(crate) use failure_hint::FailureHintSettings;
pub use failure_hint::{
    FailureHintContext, SpawnFailureDescription, describe_spawn_failure, diagnose_failure_hint,
    diagnose_handle_failure_hint, is_long_standalone_sleep,
};
pub use inputs::{
    ExecOptions, MAX_CONTEXT_LINES, MAX_TAIL_LINES, VerifyCompact, validate_command_and_stdin,
    validate_common_option_bounds,
};
pub use native_process::{
    PWSH_INLINE_LIMIT, PYTHON_DIRECT_LIMIT, build_pwsh_source, encode_pwsh_utf16le_base64,
    prepare_pwsh_spawn, prepare_python_spawn,
};
pub use pathconv::check_windows_switch_warning;
pub use preflight::{PreflightError, check_windows_cwd, normalize_windows_cwd};
#[cfg(test)]
pub(crate) use process_handle::ProcessHandleArgs;
pub use process_handle::{ExitSnapshot, KillReason, ProcessHandle, StopResult};
pub use runner::{
    ForegroundOutcome, Heartbeat, LaunchError, LaunchRequest, format_heartbeat_detail, launch,
    run_with_foreground_budget, run_with_foreground_budget_abortable,
};
pub(crate) use runner::{launch_background, launch_with_interpreter};
pub use runtimes::Runtime;
