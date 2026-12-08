//! Tier 3 multi-runtime process execution engine (`bash`, `pwsh`, `python`, `wsl`).

mod bash_process;
mod direct_spawn;
mod failure_hint;
mod inputs;
mod native_process;
mod pathconv;
mod preflight;
mod process_handle;
mod runner;
mod runtimes;
mod wsl_process;
mod wsl_session_guard;
mod wsl_session_stop;
mod wsl_spawn;

pub use bash_process::{
    MAX_DIRECT_COMMAND_BYTES, MSYS_EXEC_ARGUMENT_BYTES, PreparedCommand, prepare_bash_spawn,
};
pub use failure_hint::{
    FailureHintContext, SpawnFailureDescription, describe_spawn_failure, diagnose_failure_hint,
    diagnose_handle_failure_hint, is_long_standalone_sleep,
};
pub use inputs::{
    ExecOptions, MAX_CONTEXT_LINES, MAX_TAIL_LINES, VerifyCompact, compile_exec_filter,
    validate_command_and_stdin, validate_common_option_bounds,
};
pub use native_process::{
    PWSH_INLINE_LIMIT, PYTHON_DIRECT_LIMIT, build_pwsh_source, encode_pwsh_utf16le_base64,
    prepare_pwsh_spawn, prepare_python_spawn,
};
pub use pathconv::check_windows_switch_warning;
pub use preflight::{PreflightError, check_windows_cwd, normalize_windows_cwd, normalize_wsl_cwd};
#[cfg(test)]
pub(crate) use process_handle::ProcessHandleArgs;
pub use process_handle::{ExitSnapshot, KillReason, ProcessHandle, StopResult};
pub(crate) use runner::launch_with_interpreter;
pub use runner::{
    ForegroundOutcome, Heartbeat, LaunchError, LaunchRequest, format_heartbeat_detail, launch,
    run_with_foreground_budget, run_with_foreground_budget_abortable,
};
pub use runtimes::Runtime;
pub use wsl_process::{
    WslScopeControl, WslSpawnOptions, WslSpawnedProcess, WslStopResult, drain_wsl_guards,
};
pub use wsl_session_guard::{drain_session_daemons_sync, probe_wsl_cwd_via_session_guard};
#[cfg(test)]
pub(crate) use wsl_session_guard::{
    is_session_guard_registered_for_test, spawn_mock_session_guard_for_test,
};
pub use wsl_spawn::spawn_wsl_process;
