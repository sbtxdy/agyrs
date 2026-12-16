//! Unified subprocess launch primitive (`launch`) and foreground budget/handoff orchestrator
//! (`run_with_foreground_budget`), independent of MCP protocol transport.

use crate::env::{invalidate_direct_exec_path, merge_extra_env_case_insensitive};
use crate::exec::bash_process::prepare_bash_spawn;
use crate::exec::direct_spawn::{
    DirectSpawnPlan, prepare_bash_micro, prepare_batch_shim_plan, try_prepare_direct_spawn,
};
use crate::exec::failure_hint::{FailureHintSettings, describe_spawn_failure};
use crate::exec::inputs::{ExecOptions, validate_command_and_stdin};
use crate::exec::native_process::{prepare_pwsh_spawn, prepare_python_spawn};
use crate::exec::process_handle::{ExitSnapshot, KillReason, ProcessHandle, ProcessHandleArgs};
use crate::exec::runtimes::Runtime;
use crate::output::RawByteTap;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::HEARTBEAT_MS;
use crate::shared::tools::ReachableExits;
use crate::shared::win_path::is_batch_path;
use crate::win32::SpawnSpec;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Protocol-agnostic progress heartbeat sink (implemented by MCP progress notifications in Tier 6).
pub trait Heartbeat: Send + Sync {
    fn beat(&self, phase: &str, detail: Option<&str>);
    fn finish(&self, phase: &str, detail: Option<&str>);
}

/// Complete specification passed to [`launch`].
#[derive(Debug, Clone)]
pub struct LaunchRequest {
    pub runtime: Runtime,
    pub executable: PathBuf,
    pub command: String,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub extra_env: Vec<(String, String)>,
    pub stdin: Option<String>,
    pub login: bool,
    pub options: ExecOptions,
    pub reachable_exits: ReachableExits,
    pub spill_dir: Option<PathBuf>,
    pub stdout_tap: Option<RawByteTap>,
    pub stderr_tap: Option<RawByteTap>,
}

/// Structured error returned when [`launch`] cannot start the requested process.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{code}: {message}")]
pub struct LaunchError {
    pub code: ErrorCode,
    pub message: String,
    pub hint: Option<String>,
}

/// Result of waiting for a live [`ProcessHandle`] inside a foreground budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForegroundOutcome {
    /// The command completed (naturally, via timeout kill, or via session shutdown).
    Completed(ExitSnapshot),
    /// The foreground budget expired, the request was cancelled, or a timeout kill failed while
    /// the process remained alive — ownership of the SAME handle transfers to the job registry.
    HandedOff { timed_out: bool, kill_failed: bool },
}

fn cleanup_failed_temp_script(temp_script: Option<PathBuf>) {
    if let Some(path) = temp_script
        && let Err(err) = std::fs::remove_file(&path)
        && crate::shared::win_path::is_transient_sharing_error(&err)
    {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(move || {
                let _ = crate::shared::win_path::remove_file_with_retry(&path);
            });
        } else {
            let _ = crate::shared::win_path::remove_file_with_retry(&path);
        }
    }
}

async fn spawn_failed(err: &std::io::Error, req: &LaunchRequest) -> LaunchError {
    let desc = describe_spawn_failure(err, &req.cwd, &req.executable, req.runtime).await;
    LaunchError {
        code: ErrorCode::SpawnFailed,
        message: desc.detail,
        hint: Some(desc.hint),
    }
}

/// Sole process-launching primitive shared by foreground `exec`, `exec_batch`, `job_start`,
/// one-shot CLI `exec`, and runtime diagnostics.
pub async fn launch(req: LaunchRequest) -> Result<Arc<ProcessHandle>, LaunchError> {
    launch_with_interpreter(req, false, None, FailureHintSettings::default()).await
}

/// The cmd.exe fallback is private to inline verification when Git Bash is absent.
pub(crate) async fn launch_with_interpreter(
    req: LaunchRequest,
    cmd_fallback: bool,
    native: Option<(Vec<String>, PathBuf)>,
    failure_hints: FailureHintSettings,
) -> Result<Arc<ProcessHandle>, LaunchError> {
    launch_inner(req, cmd_fallback, native, failure_hints, false).await
}

pub(crate) async fn launch_background(
    mut req: LaunchRequest,
    failure_hints: FailureHintSettings,
    interactive: bool,
) -> Result<Arc<ProcessHandle>, LaunchError> {
    if interactive {
        // Reserve the pipe even without initial bytes. The background service
        // delivers any initial input in order and reports a failed write.
        req.stdin = Some(String::new());
    }
    launch_inner(req, false, None, failure_hints, interactive).await
}

async fn launch_inner(
    mut req: LaunchRequest,
    cmd_fallback: bool,
    native: Option<(Vec<String>, PathBuf)>,
    failure_hints: FailureHintSettings,
    interactive: bool,
) -> Result<Arc<ProcessHandle>, LaunchError> {
    let spawn_invalid = |msg: String| LaunchError {
        code: ErrorCode::SpawnFailed,
        message: msg.clone(),
        hint: Some(msg),
    };
    validate_command_and_stdin(&req.command, req.stdin.as_deref()).map_err(spawn_invalid)?;
    if native.is_some() != (req.runtime == Runtime::Native)
        || (native.is_some() && (cmd_fallback || req.login))
    {
        return Err(spawn_invalid("Invalid native launch mode.".into()));
    }
    let (mut native_args, native_target) = native.unzip();
    let encoding = req.options.encoding.unwrap_or_default();
    let merge_stderr = req.options.effective_merge_stderr();
    let strip_ansi = req.options.effective_strip_ansi();

    if !req.extra_env.is_empty() {
        merge_extra_env_case_insensitive(&mut req.env, &req.extra_env);
    }
    // Literal argv has no source shell to fall back to. Fail closed if cmd_batch cannot
    // represent the request, including after any environment overrides were merged.
    let direct_spec = if let Some(args) = native_args.take_if(|_| is_batch_path(&req.executable)) {
        let plan =
            prepare_batch_shim_plan(&req, req.executable.clone(), args).ok_or_else(|| {
                spawn_invalid(
                    "Cannot safely launch this batch file with the supplied argv, cwd or COMSPEC."
                        .into(),
                )
            })?;
        Some(plan)
    } else if !cmd_fallback && native_args.is_none() {
        try_prepare_direct_spawn(&req)
    } else {
        None
    };
    let has_stdin = req.stdin.is_some();
    let env = std::mem::take(&mut req.env);
    let runtime = req.runtime;
    let exe = req.executable.clone();
    let cmd_owned = req.command.clone();
    let cwd_owned = req.cwd.clone();
    let login = req.login;
    let stdin_owned = req.stdin.take();
    // A handed-off process keeps the same handles, so reserve its console before launch.
    let private_console = req.reachable_exits.job_kill;
    let spawn_res = tokio::task::spawn_blocking(move || {
        // Admission precedes FIFO queuing. Reject a link that changed while waiting.
        if let Some(target) = native_target
            && std::fs::canonicalize(&exe)? != target
        {
            invalidate_direct_exec_path(&exe);
            return Err(std::io::Error::other(
                "Native program target changed after admission.",
            ));
        }
        if let Some(direct) = direct_spec {
            let attempt = match direct {
                DirectSpawnPlan::Native(spec) => spec
                    .spawn(private_console)
                    .inspect_err(|_| invalidate_direct_exec_path(&spec.executable)),
                DirectSpawnPlan::Batch { spec, batch_path } => spec
                    .spawn_cmd_batch(&batch_path, private_console)
                    .inspect_err(|_| invalidate_direct_exec_path(&batch_path)),
            };
            match attempt {
                Ok(proc) => return Ok((proc, stdin_owned.map(String::into_bytes), None)),
                Err(err) if runtime == Runtime::Native => return Err(err),
                Err(_) => {}
            }
        } else if !cmd_fallback
            && runtime == Runtime::Bash
            && !login
            && !has_stdin
            && !interactive
            && let Some((spec, input)) =
                prepare_bash_micro(&exe, &cmd_owned, &cwd_owned, &env, merge_stderr)
        {
            match spec.spawn(private_console) {
                Ok(proc) => return Ok((proc, input, None)),
                Err(_) => invalidate_direct_exec_path(&spec.executable),
            }
        }
        if cmd_fallback || native_args.is_some() {
            let spec = SpawnSpec {
                executable: exe,
                args: native_args.unwrap_or_default(),
                cwd: cwd_owned,
                env,
                has_stdin,
                merge_stderr,
                use_job: true,
            };
            let proc = if cmd_fallback {
                spec.spawn_cmd_command(&cmd_owned, private_console)?
            } else {
                spec.spawn(private_console)
                    .inspect_err(|_| invalidate_direct_exec_path(&spec.executable))?
            };
            return Ok((proc, stdin_owned.map(String::into_bytes), None));
        }
        let prepared = match runtime {
            Runtime::Bash => prepare_bash_spawn(
                &exe,
                &cmd_owned,
                login,
                &cwd_owned,
                env,
                has_stdin,
                merge_stderr,
            ),
            Runtime::Pwsh => {
                prepare_pwsh_spawn(&exe, &cmd_owned, &cwd_owned, env, has_stdin, merge_stderr)
            }
            Runtime::Python => {
                prepare_python_spawn(&exe, &cmd_owned, &cwd_owned, env, has_stdin, merge_stderr)
            }
            Runtime::Native => unreachable!("native argv already dispatched"),
        }?;
        match prepared.spec.spawn(private_console) {
            Ok(proc) => Ok((
                proc,
                stdin_owned.map(String::into_bytes),
                prepared.temp_script,
            )),
            Err(err) => {
                cleanup_failed_temp_script(prepared.temp_script);
                Err(err)
            }
        }
    })
    .await
    .map_err(|join_err| std::io::Error::other(format!("spawn task panicked: {join_err}")))
    .and_then(|res| res);
    let (spawned, stdin_bytes, temp_script) = match spawn_res {
        Ok(triple) => triple,
        Err(err) => return Err(spawn_failed(&err, &req).await),
    };

    let handle_args = ProcessHandleArgs {
        spawned,
        runtime: req.runtime,
        cwd: req.cwd,
        merge_stderr,
        stdout_encoding: encoding,
        stderr_encoding: encoding,
        strip_ansi,
        spill_dir: req.spill_dir,
        stdout_tap: req.stdout_tap,
        stderr_tap: req.stderr_tap,
        stdin_bytes,
        temp_script,
    };
    ProcessHandle::from_spawned_with_hints(handle_args, failure_hints, interactive).map_err(|err| {
        LaunchError {
            code: ErrorCode::SpawnFailed,
            message: err.to_string(),
            hint: Some(format!("Failed to initialize process I/O threads: {err}")),
        }
    })
}

/// Format live progress heartbeat metrics for a running [`ProcessHandle`].
pub fn format_heartbeat_detail(handle: &ProcessHandle) -> String {
    format!(
        "elapsed_ms={} stdout_bytes={} stderr_bytes={}",
        handle.elapsed_ms(),
        handle.stdout().total_bytes(),
        handle.stderr().total_bytes()
    )
}

/// Wait on `handle` up to `budget`, enforcing foreground handoff, fail-fast abort, and shutdown rules:
///
/// - When `budget` is `None` (one-shot CLI mode): never hands off; waits for natural/timeout exit,
///   stopping the process tree on `cancel` (`KillReason::Kill`) or `shutdown` (`KillReason::Shutdown`).
/// - On `abort` (e.g. `exec_batch` `fail_fast`): immediately stops the process tree (`KillReason::Kill`)
///   regardless of `budget`, returning `Completed` rather than handing off.
/// - On natural completion (or timeout kill settling within the wait): returns [`ForegroundOutcome::Completed`].
/// - On `shutdown`: stops the process tree immediately; returns `Completed` when stopped or
///   `HandedOff { timed_out: false, kill_failed: true }` if tree teardown failed while still running.
/// - When `budget` and the process lifetime expire together: stops the process tree first rather
///   than handing off an expired command.
/// - On `cancel` (with `budget: Some`) or normal `budget` expiry: clears only a non-explicit (default)
///   timeout, keeps an explicit timeout running for its remaining duration, and hands off the SAME handle.
pub async fn run_with_foreground_budget(
    handle: &Arc<ProcessHandle>,
    budget: Option<Duration>,
    explicit_timeout: bool,
    cancel: CancellationToken,
    shutdown: CancellationToken,
    heartbeat: Option<&dyn Heartbeat>,
) -> ForegroundOutcome {
    run_with_foreground_budget_abortable(
        handle,
        budget,
        explicit_timeout,
        cancel,
        shutdown,
        heartbeat,
        None,
    )
    .await
}

/// Variant of [`run_with_foreground_budget`] accepting an optional `abort` token that kills the
/// process tree immediately (`KillReason::Kill`) instead of handing off to background jobs.
pub async fn run_with_foreground_budget_abortable(
    handle: &Arc<ProcessHandle>,
    budget: Option<Duration>,
    explicit_timeout: bool,
    cancel: CancellationToken,
    shutdown: CancellationToken,
    heartbeat: Option<&dyn Heartbeat>,
    abort: Option<CancellationToken>,
) -> ForegroundOutcome {
    if let Some(hb) = heartbeat {
        let detail = format_heartbeat_detail(handle);
        hb.finish("running", Some(&detail));
    }

    let mut done_rx = handle.subscribe_done();
    if let Some(snap) = done_rx.borrow().clone() {
        return ForegroundOutcome::Completed(snap);
    }

    if shutdown.is_cancelled() {
        return handle_stop(handle, KillReason::Shutdown).await;
    }

    if abort.as_ref().is_some_and(CancellationToken::is_cancelled)
        && !(budget.is_some() && cancel.is_cancelled())
    {
        return handle_stop(handle, KillReason::Kill).await;
    }

    let mut kill_fail_rx = handle.subscribe_kill_failure();
    let budget_sleep = async {
        match budget {
            Some(dur) => tokio::time::sleep(dur).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(budget_sleep);

    let mut heartbeat_interval = tokio::time::interval(Duration::from_millis(HEARTBEAT_MS));
    heartbeat_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    if heartbeat.is_some() {
        // Consume the immediate first tick so beats fire every `HEARTBEAT_MS` after the initial report.
        heartbeat_interval.tick().await;
    }

    enum WakeReason {
        Shutdown,
        Completed(Option<ExitSnapshot>),
        KillFailed,
        Aborted,
        Cancelled,
        BudgetExpired,
    }

    let wake = loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break WakeReason::Shutdown,
            res = done_rx.wait_for(|v| v.is_some()) => {
                // Extract snapshot inside select arm without awaiting so `watch::Ref` never crosses `.await`.
                let maybe_snap = res.ok().and_then(|guard| guard.clone());
                break WakeReason::Completed(maybe_snap);
            }
            changed = kill_fail_rx.changed() => {
                if changed.is_ok() && handle.kill_failed() && !handle.is_exited() {
                    break WakeReason::KillFailed;
                }
            }
            () = cancel.cancelled(), if budget.is_some() => break WakeReason::Cancelled,
            () = async {
                match abort.as_ref() {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            }, if abort.is_some() => break WakeReason::Aborted,
            () = cancel.cancelled(), if budget.is_none() => break WakeReason::Cancelled,
            () = &mut budget_sleep => break WakeReason::BudgetExpired,
            _ = heartbeat_interval.tick(), if heartbeat.is_some() => {
                if let Some(hb) = heartbeat {
                    let detail = format_heartbeat_detail(handle);
                    hb.beat("running", Some(&detail));
                }
            }
        }
    };

    match wake {
        WakeReason::Completed(Some(snap)) => ForegroundOutcome::Completed(snap),
        WakeReason::Completed(None) => ForegroundOutcome::Completed(handle.wait_settled().await),
        WakeReason::Shutdown => handle_stop(handle, KillReason::Shutdown).await,
        WakeReason::KillFailed => settle_or_kill_failed(handle).await,
        WakeReason::Aborted => handle_stop(handle, KillReason::Kill).await,
        WakeReason::Cancelled if budget.is_none() => handle_stop(handle, KillReason::Kill).await,
        WakeReason::BudgetExpired | WakeReason::Cancelled => {
            let budget = budget.expect("foreground handoff requires a budget");
            let is_budget = matches!(wake, WakeReason::BudgetExpired);

            // Once the direct shell has exited, wait only for its bounded drain.
            if handle.is_exited() {
                return ForegroundOutcome::Completed(handle.wait_settled().await);
            }

            let active_timeout_ms = handle.active_timeout_ms();
            let budget_ms = budget.as_millis().min(u128::from(u64::MAX)) as u64;
            let timeout_due = is_budget
                && active_timeout_ms > 0
                && (handle.elapsed_ms() >= active_timeout_ms || budget_ms >= active_timeout_ms);

            if timeout_due || handle.is_kill_pending() {
                // Coincident budget + execution timeout, or a timeout kill is already in flight:
                // stop the tree first and await the kill/settlement outcome.
                if timeout_due && !handle.is_kill_pending() && !handle.kill_failed() {
                    // Disarm the background timeout task before runner takes ownership of the stop.
                    handle.clear_timeout();
                    let stop_res = handle.stop(KillReason::Timeout, 0).await;
                    if stop_res.kill_failed && !handle.is_settled() && !handle.is_exited() {
                        return kill_failed_handoff();
                    }
                } else if !handle.kill_failed() {
                    // Wait for the already in-flight timeout kill to settle or fail, reusing the
                    // pre-subscribed `kill_fail_rx` so a racing `record_kill_failure()` cannot be missed.
                    let mut done_wait = handle.subscribe_done();
                    let wake_in_flight = tokio::select! {
                        biased;
                        () = shutdown.cancelled() => None,
                        res = done_wait.wait_for(|v| v.is_some()) => Some(res.ok().and_then(|g| g.clone())),
                        _ = kill_fail_rx.changed() => Some(None),
                    };
                    match wake_in_flight {
                        None => return handle_stop(handle, KillReason::Shutdown).await,
                        Some(Some(snap)) => return ForegroundOutcome::Completed(snap),
                        Some(None) => {}
                    }
                }

                if handle.is_exited() || handle.is_settled() {
                    return ForegroundOutcome::Completed(handle.wait_settled().await);
                }
                if handle.kill_failed() {
                    return kill_failed_handoff();
                }
            }

            if !explicit_timeout {
                handle.clear_timeout();
            }
            ForegroundOutcome::HandedOff {
                timed_out: is_budget,
                kill_failed: false,
            }
        }
    }
}

const fn kill_failed_handoff() -> ForegroundOutcome {
    ForegroundOutcome::HandedOff {
        timed_out: false,
        kill_failed: true,
    }
}

async fn settle_or_kill_failed(handle: &Arc<ProcessHandle>) -> ForegroundOutcome {
    if handle.is_settled() || handle.is_exited() {
        ForegroundOutcome::Completed(handle.wait_settled().await)
    } else {
        kill_failed_handoff()
    }
}

async fn handle_stop(handle: &Arc<ProcessHandle>, reason: KillReason) -> ForegroundOutcome {
    if handle.is_settled() {
        return ForegroundOutcome::Completed(handle.wait_settled().await);
    }
    let stop = handle.stop(reason, 0).await;
    if handle.is_settled() || handle.is_exited() {
        ForegroundOutcome::Completed(handle.wait_settled().await)
    } else {
        ForegroundOutcome::HandedOff {
            timed_out: false,
            kill_failed: stop.kill_failed || !stop.stopped,
        }
    }
}

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;
