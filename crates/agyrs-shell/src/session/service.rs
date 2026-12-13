//! Top-level session execution service unifying `exec`, `job_start` (with optional `ready`),
//! `exec_batch`, one-shot CLI execution, and deterministic session shutdown.

pub(crate) use crate::session::validate::validate_execute_request_with_cache;
pub use crate::session::validate::{
    ExecuteRequest, JobStartReady, OneShotExecInput, validate_execute_request,
};

use crate::audit::AuditRecord;
use crate::exec::{Heartbeat, KillReason, LaunchRequest, ProcessHandle, StopResult};
use crate::jobs::{
    AuditTarget, JobListRequest, JobMode, JobRegistration, JobRegistry, PreparedRead,
    ReadJobRequest, StopJobRequest, StopJobsRequest, list_job_summaries, prepare_read,
    read_prepared_job, stop_job, stop_jobs,
};
use crate::output::{BuildOutputCompactor, RawByteTap, maybe_spawn_auto_spill_gc};
use crate::session::admission::{
    AdmissionOutcome, AdmissionRequest, AdmittedLaunch, StaticWorkspaceProvider, WorkspaceProvider,
    admit_execution_with_policy, build_exec_audit, finalize_failure_outcome, flush_session_audits,
};
use crate::session::batch::{BatchRequest, BatchRunCtx, prepare_batch_items, run_batch_with_ctx};
use crate::session::batch_dag::{DagCapture, DagNodeOutput};
use crate::session::foreground::{ForegroundRunOpts, TrackedHandles};
use crate::session::foreground_result::DeferredScreenLog;
use crate::session::outcomes::ExecOutcome;
use crate::session::semaphore::FifoSemaphore;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{
    EXIT_DRAIN_HARD_CAP_MS, FOREGROUND_MS, INLINE_VERIFY_CONCURRENCY, KILL_GRACE_MS,
    MAX_ACTIVE_PROCESSES, MAX_BACKGROUND_JOBS, MAX_CONCURRENCY,
};
use crate::shared::tools::ReachableExits;
use crate::win32::{ServerJob, suppress_wer_dialogs};
use agyrs_core::limits::HostProfile;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

// Process-wide outer Job Object guarding the entire server process. Stored in a `static OnceLock`
// so dropping an individual `ExecutionService` (e.g. in tests or embedded sessions) never closes
// the `KILL_ON_JOB_CLOSE` handle while the current process is still running.
static OUTER_SERVER_JOB: OnceLock<Option<ServerJob>> = OnceLock::new();

fn validate_synchronous_limits(
    foreground_wait_ms: Option<u64>,
    timeout_ms: Option<u64>,
) -> Result<(), String> {
    if foreground_wait_ms.is_some() {
        return Err(
            "foreground_wait_ms requires job_wait. Omit it for synchronous execution.".into(),
        );
    }
    if timeout_ms.is_some_and(|ms| ms > FOREGROUND_MS) {
        return Err(format!(
            "timeout_ms must be at most {FOREGROUND_MS} without job_wait."
        ));
    }
    Ok(())
}

pub(super) fn ensure_server_job_attached() {
    let _ = OUTER_SERVER_JOB.get_or_init(|| {
        suppress_wer_dialogs();
        match ServerJob::attach_current_process() {
            Ok(job) => Some(job),
            Err(err) => {
                eprintln!(
                    "agyrs-shell: Windows ServerJob unavailable (falling back to per-command stop): {err}"
                );
                None
            }
        }
    });
}

pub(super) fn new_audit_id() -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("aud-{}", &hex[..16])
}

pub(super) fn base_exec_audit(
    admitted: &AdmittedLaunch,
    req: &ExecuteRequest,
    phase: &str,
) -> AuditRecord {
    build_exec_audit(
        &admitted.audit_id,
        admitted.runtime,
        Some(&admitted.cwd_display),
        &req.command,
        phase,
    )
}

pub(super) fn build_job_registration(
    admitted: &AdmittedLaunch,
    command: &str,
    handle: &Arc<ProcessHandle>,
    mode: JobMode,
    requested_timeout_ms: u64,
    queued_ms: u64,
) -> JobRegistration {
    JobRegistration {
        mode,
        audit_id: Some(admitted.audit_id.clone()),
        runtime: admitted.runtime,
        command: command.to_string(),
        cwd: admitted.cwd_display.clone(),
        handle: Arc::clone(handle),
        requested_timeout_ms,
        queued_ms,
        warnings: admitted.warnings.clone(),
        spawn_error: None,
    }
}

/// Per-item execution options passed from `exec_batch` workers into `ExecutionService`.
pub(crate) struct BatchItemExecOpts {
    pub(crate) filter: Option<Regex>,
    pub(crate) batch_deadline: Instant,
    pub(crate) omit_passing_output: bool,
    pub(crate) compact_screen_budget: Option<usize>,
    pub(crate) allow_roots: bool,
    pub(crate) extra_env: Vec<(String, String)>,
    pub(crate) capture_dag_stdout: Option<DagCapture>,
    pub(crate) abort: Option<CancellationToken>,
}

pub(super) fn fail_fast_not_started_result() -> BatchItemExecResult {
    BatchItemExecResult {
        payload: json!({
            "status": "not_started",
            "error_code": ErrorCode::BatchFailFast,
            "hint": "An earlier item failed before this item started.",
        }),
        clean_success: false,
        deferred_log: None,
        dag_stdout: None,
    }
}

/// Internal result bundle returned by foreground/batch-item execution paths.
pub(crate) struct BatchItemExecResult {
    pub(crate) payload: Value,
    pub(crate) clean_success: bool,
    pub(crate) deferred_log: Option<DeferredScreenLog>,
    pub(crate) dag_stdout: Option<Result<DagNodeOutput, String>>,
}
/// Shared per-call transport inputs threaded across foreground and background execution stages.
pub(super) struct CallCtx<'a> {
    pub(super) cancel: CancellationToken,
    pub(super) heartbeat: Option<&'a dyn Heartbeat>,
    pub(super) compact_screen_budget: Option<usize>,
    pub(super) allow_roots: bool,
}

/// Optional configuration for constructing an [`ExecutionService`].
#[derive(Clone)]
pub struct ExecutionServiceConfig {
    pub jobs: Arc<JobRegistry>,
    pub semaphore: Arc<FifoSemaphore>,
    pub workspace: Arc<dyn WorkspaceProvider>,
    pub audit_target: AuditTarget,
    pub spill_dir: Option<PathBuf>,
    pub stdout_tap: Option<RawByteTap>,
    pub stderr_tap: Option<RawByteTap>,
    pub one_shot: bool,
    pub reachable_exits: Option<ReachableExits>,
    pub output_compactor: Option<Arc<dyn BuildOutputCompactor>>,
    pub read_only_dirs: Vec<PathBuf>,
}

impl Default for ExecutionServiceConfig {
    fn default() -> Self {
        let jobs = Arc::new(JobRegistry::new());
        let audit_target = jobs.limits().audit_target.clone();
        Self {
            jobs,
            semaphore: Arc::new(FifoSemaphore::new(MAX_CONCURRENCY)),
            workspace: Arc::new(StaticWorkspaceProvider::current_dir()),
            audit_target,
            spill_dir: None,
            stdout_tap: None,
            stderr_tap: None,
            one_shot: false,
            reachable_exits: None,
            output_compactor: None,
            read_only_dirs: Vec::new(),
        }
    }
}

/// Session-scoped execution orchestrator owning the foreground FIFO gate, job/log registry,
/// workspace provider, and shutdown lifecycle.
pub struct ExecutionService {
    host: OnceLock<HostProfile>,
    pub(super) verify_slots: FifoSemaphore,
    pub(super) verify_in_flight: AtomicUsize,
    pub(super) verify_tracked_in_flight: AtomicUsize,
    pub(super) jobs: Arc<JobRegistry>,
    pub(super) semaphore: Arc<FifoSemaphore>,
    pub(super) shutdown: CancellationToken,
    pub(super) background_launches: tokio::sync::RwLock<()>,
    #[cfg(test)]
    pub(super) before_background_registration:
        OnceLock<(tokio::sync::mpsc::Sender<u32>, tokio::sync::Notify)>,
    workspace: Arc<dyn WorkspaceProvider>,
    pub(super) audit_target: AuditTarget,
    pub(super) spill_dir: Option<PathBuf>,
    pub(super) stdout_tap: Option<RawByteTap>,
    pub(super) stderr_tap: Option<RawByteTap>,
    one_shot_default: bool,
    reachable_exits: ReachableExits,
    pub(super) read_only_dirs: Vec<PathBuf>,
    pub(super) output_compactor: Option<Arc<dyn BuildOutputCompactor>>,
    pub(super) tracked_handles: TrackedHandles,
}

impl fmt::Debug for ExecutionService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionService")
            .field("in_flight", &self.in_flight_count())
            .field("verify_in_flight", &self.verify_in_flight_count())
            .field("jobs", &self.jobs)
            .field("semaphore", &self.semaphore)
            .finish()
    }
}

impl ExecutionService {
    /// Construct a new session execution service with default limits and current-dir workspace.
    pub fn new(workspace: Arc<dyn WorkspaceProvider>) -> Arc<Self> {
        Self::with_config(ExecutionServiceConfig {
            workspace,
            ..ExecutionServiceConfig::default()
        })
    }

    pub(crate) fn host_profile(&self) -> HostProfile {
        self.host
            .get()
            .copied()
            .unwrap_or_else(|| HostProfile::resolve(""))
    }

    pub(crate) fn on_client_info(&self, name: &str) {
        let name = name.trim();
        if !name.is_empty() {
            self.host.get_or_init(|| HostProfile::resolve(name));
        }
    }

    /// Construct a new session execution service with explicit registries, limits and workspace.
    pub fn with_config(cfg: ExecutionServiceConfig) -> Arc<Self> {
        if cfg.spill_dir.is_none() && !cfg.one_shot {
            maybe_spawn_auto_spill_gc();
        }
        let reachable_exits = cfg
            .reachable_exits
            .unwrap_or_else(|| ReachableExits::from_one_shot(cfg.one_shot));
        Arc::new(Self {
            host: HostProfile::environment_override()
                .map(OnceLock::from)
                .unwrap_or_default(),
            verify_slots: FifoSemaphore::new(INLINE_VERIFY_CONCURRENCY),
            verify_in_flight: AtomicUsize::new(0),
            verify_tracked_in_flight: AtomicUsize::new(0),
            jobs: cfg.jobs,
            semaphore: cfg.semaphore,
            shutdown: CancellationToken::new(),
            background_launches: tokio::sync::RwLock::new(()),
            #[cfg(test)]
            before_background_registration: OnceLock::new(),
            workspace: cfg.workspace,
            audit_target: cfg.audit_target,
            spill_dir: cfg.spill_dir,
            stdout_tap: cfg.stdout_tap,
            stderr_tap: cfg.stderr_tap,
            one_shot_default: cfg.one_shot,
            reachable_exits,
            read_only_dirs: cfg.read_only_dirs,
            output_compactor: cfg.output_compactor,
            tracked_handles: TrackedHandles::new(),
        })
    }

    /// Session job and retained-log registry shared with `log_read`, `job_wait`, `job_list`, and `job_kill`.
    pub fn jobs(&self) -> &Arc<JobRegistry> {
        &self.jobs
    }

    /// Session foreground FIFO semaphore.
    pub fn semaphore(&self) -> &Arc<FifoSemaphore> {
        &self.semaphore
    }

    /// Session shutdown cancellation token.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Upfront validation and regex precompilation for `log_read` / `job_wait` against this session.
    pub fn prepare_read(&self, req: &ReadJobRequest) -> Result<PreparedRead, String> {
        prepare_read(req, &self.jobs)
    }

    /// Execute a previously validated `log_read` / `job_wait` request against this session's jobs/logs.
    pub async fn read_prepared(
        &self,
        req: &ReadJobRequest,
        prepared: PreparedRead,
        cancel: CancellationToken,
        heartbeat: Option<&dyn Heartbeat>,
        compact_screen_budget: Option<usize>,
    ) -> Value {
        read_prepared_job(
            req,
            &self.jobs,
            prepared,
            cancel,
            heartbeat,
            compact_screen_budget,
            self.output_compactor.as_deref(),
        )
        .await
    }

    /// `job_list` query against this session's jobs and retained foreground logs.
    pub fn list_jobs(&self, req: &JobListRequest, compact_screen_budget: Option<usize>) -> Value {
        list_job_summaries(&self.jobs, req, compact_screen_budget)
    }

    /// Stop one job's owned process tree in this session.
    pub async fn stop_job(&self, req: &StopJobRequest) -> Value {
        stop_job(req, &self.jobs).await
    }

    /// Stop 1–16 jobs concurrently in this session.
    pub async fn stop_jobs(&self, req: &StopJobsRequest) -> Value {
        stop_jobs(req, &self.jobs).await
    }

    /// Number of currently running foreground handles not yet handed off or settled.
    pub fn in_flight_count(&self) -> usize {
        self.tracked_handles.in_flight_count()
    }

    /// Number of currently active inline `apply_edits --verify` runs (including slot waiters).
    pub fn verify_in_flight_count(&self) -> usize {
        self.verify_in_flight.load(Ordering::Acquire)
    }

    /// Active inline `apply_edits --verify` runs not yet registered in `tracked_handles`, so
    /// callers summing `in_flight_count() + verify_untracked_in_flight_count()` do not double-count
    /// a running verify child process.
    pub fn verify_untracked_in_flight_count(&self) -> usize {
        self.verify_in_flight
            .load(Ordering::Acquire)
            .saturating_sub(self.verify_tracked_in_flight.load(Ordering::Acquire))
    }

    /// Live PIDs across both in-flight foreground commands and registered running jobs.
    pub fn running_pids(&self) -> Vec<u32> {
        let mut seen = HashSet::new();
        self.tracked_handles.collect_running_pids(&mut seen);
        for pid in self.jobs.running_pids() {
            if pid != 0 {
                seen.insert(pid);
            }
        }
        seen.into_iter().collect()
    }

    /// Execute one foreground (`exec`), background (`job_start`), or one-shot CLI command.
    ///
    /// Returns `Err(message)` ONLY for upfront argument validation failures (MCP `-32602`).
    /// All runtime errors, preflight errors, timeouts, cancellations, and handoffs return `Ok(Value)`.
    pub async fn execute(
        self: &Arc<Self>,
        req: ExecuteRequest,
        cancel: CancellationToken,
        heartbeat: Option<&dyn Heartbeat>,
        compact_screen_budget: Option<usize>,
    ) -> Result<Value, String> {
        self.execute_with_roots(req, cancel, heartbeat, compact_screen_budget, true)
            .await
    }

    /// Execute one command with explicit control over whether client `roots/list` may be queried.
    pub async fn execute_with_roots(
        self: &Arc<Self>,
        req: ExecuteRequest,
        cancel: CancellationToken,
        heartbeat: Option<&dyn Heartbeat>,
        compact_screen_budget: Option<usize>,
        allow_roots: bool,
    ) -> Result<Value, String> {
        let validated = validate_execute_request(&req)?;
        let one_shot = req.one_shot || self.one_shot_default;
        if !one_shot && !req.effective_background() && !self.can_handoff() {
            validate_synchronous_limits(req.foreground_wait_ms, req.timeout_ms)?;
        }
        let call = CallCtx {
            cancel,
            heartbeat,
            compact_screen_budget,
            allow_roots,
        };
        let BatchItemExecResult { payload: val, .. } = self
            .execute_internal(
                &req,
                validated.ready_pattern,
                call,
                ForegroundRunOpts {
                    filter: validated.filter,
                    compact_screen_budget,
                    one_shot,
                    reachable_exits: self.effective_exits(one_shot),
                    ..ForegroundRunOpts::default()
                },
            )
            .await;
        Ok(val)
    }

    /// Validate and execute a batch of 1–16 independent foreground commands within one shared budget.
    pub async fn execute_batch(
        self: &Arc<Self>,
        req: BatchRequest,
        cancel: CancellationToken,
        heartbeat: Option<&dyn Heartbeat>,
        compact_screen_budget: Option<usize>,
    ) -> Result<Value, String> {
        self.execute_batch_with_roots(req, cancel, heartbeat, compact_screen_budget, true)
            .await
    }

    /// Validate and execute a batch with explicit control over whether client `roots/list` may be queried.
    pub async fn execute_batch_with_roots(
        self: &Arc<Self>,
        req: BatchRequest,
        cancel: CancellationToken,
        heartbeat: Option<&dyn Heartbeat>,
        compact_screen_budget: Option<usize>,
        allow_roots: bool,
    ) -> Result<Value, String> {
        let items = prepare_batch_items(&req)?;
        if !self.can_handoff() {
            validate_synchronous_limits(req.foreground_wait_ms, req.timeout_ms)?;
            for (index, command) in req.commands.iter().enumerate() {
                validate_synchronous_limits(None, command.timeout_ms)
                    .map_err(|error| format!("commands[{index}]: {error}"))?;
            }
        }
        Ok(run_batch_with_ctx(
            self,
            &req,
            &items,
            BatchRunCtx {
                cancel,
                heartbeat,
                compact_screen_budget,
                allow_roots,
            },
        )
        .await)
    }

    pub(crate) async fn execute_batch_item(
        self: &Arc<Self>,
        req: &ExecuteRequest,
        opts: BatchItemExecOpts,
        cancel: CancellationToken,
    ) -> BatchItemExecResult {
        let call = CallCtx {
            cancel,
            heartbeat: None,
            compact_screen_budget: opts.compact_screen_budget,
            allow_roots: opts.allow_roots,
        };
        self.execute_internal(
            req,
            None,
            call,
            ForegroundRunOpts {
                filter: opts.filter,
                batch_deadline: Some(opts.batch_deadline),
                omit_passing_output: opts.omit_passing_output,
                compact_screen_budget: opts.compact_screen_budget,
                defer_screen_log: opts.compact_screen_budget.is_some(),
                reachable_exits: self.effective_exits(false),
                extra_env: opts.extra_env,
                capture_dag_stdout: opts.capture_dag_stdout,
                abort: opts.abort,
                ..ForegroundRunOpts::default()
            },
        )
        .await
    }

    async fn execute_internal(
        self: &Arc<Self>,
        req: &ExecuteRequest,
        ready_pattern: Option<Regex>,
        call: CallCtx<'_>,
        fg_opts: ForegroundRunOpts,
    ) -> BatchItemExecResult {
        let run_in_background = req.effective_background();
        if !call.cancel.is_cancelled()
            && fg_opts
                .abort
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            return fail_fast_not_started_result();
        }
        let admit_req = AdmissionRequest {
            command: req.command.clone(),
            native_args: req.native_args.clone(),
            runtime: req.shell,
            cwd: req.cwd.clone(),
            timeout_ms: req.timeout_ms,
            run_in_background,
            audit_id: new_audit_id(),
            batch_deadline: fg_opts.batch_deadline,
            no_roots: !call.allow_roots,
        };

        let abort_tok = fg_opts.abort.clone();
        let admit_outcome = tokio::select! {
            biased;
            () = async {
                match abort_tok.as_ref() {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            }, if abort_tok.is_some() && !call.cancel.is_cancelled() => return fail_fast_not_started_result(),
            res = Box::pin(admit_execution_with_policy(
                &admit_req,
                self.workspace.as_ref(),
                &self.audit_target,
                &self.read_only_dirs,
                self.host_profile().kind,
                call.cancel.clone(),
                self.shutdown.clone(),
            )) => res,
        };
        let admitted = match admit_outcome {
            AdmissionOutcome::Admitted(a) => a,
            AdmissionOutcome::Rejected(val) => {
                return BatchItemExecResult {
                    payload: val,
                    clean_success: false,
                    deferred_log: None,
                    dag_stdout: None,
                };
            }
        };

        if self.shutdown.is_cancelled() {
            let out = ExecOutcome::server_closed(
                &admitted.audit_id,
                "The server session ended before launch.",
            );
            return BatchItemExecResult {
                payload: self.record_post_admit_failure(&admitted, req, out, "session-closed"),
                clean_success: false,
                deferred_log: None,
                dag_stdout: None,
            };
        }

        if run_in_background {
            let v = Box::pin(self.run_background(req, admitted, ready_pattern, call)).await;
            BatchItemExecResult {
                payload: v,
                clean_success: false,
                deferred_log: None,
                dag_stdout: None,
            }
        } else {
            Box::pin(self.run_foreground(req, &admitted, call, fg_opts)).await
        }
    }

    pub(super) fn capacity_failure(&self, audit_id: &str, background: bool) -> Option<ExecOutcome> {
        let total = self.in_flight_count() + self.jobs.active_job_count(false);
        let running_bg = self.jobs.running_background();
        let limits = self.jobs.limits();
        let full = total >= limits.max_active_processes
            || (background && running_bg >= limits.max_background_jobs);
        if !full {
            return None;
        }
        let tail = if self.reachable_exits.job_kill {
            "Wait for completion or use job_kill."
        } else {
            "Wait for active processes to complete before retrying."
        };
        let hint = format!(
            "The session has {total}/{MAX_ACTIVE_PROCESSES} active processes and {running_bg}/{MAX_BACKGROUND_JOBS} background slots in use. {tail}"
        );
        Some(ExecOutcome::failure(ErrorCode::TooManyJobs, hint).with_audit_id(audit_id))
    }

    pub(super) fn record_post_admit_failure(
        &self,
        admitted: &AdmittedLaunch,
        req: &ExecuteRequest,
        outcome: ExecOutcome,
        phase: &str,
    ) -> Value {
        finalize_failure_outcome(
            outcome,
            admitted.batch_deadline,
            admitted.call_start,
            admitted.requested_timeout_ms,
            &admitted.warnings,
            &self.audit_target,
            base_exec_audit(admitted, req, phase),
        )
    }

    pub fn can_handoff(&self) -> bool {
        !self.one_shot_default && self.reachable_exits.job_wait
    }

    fn effective_exits(&self, one_shot: bool) -> ReachableExits {
        if one_shot {
            ReachableExits::cli_only()
        } else {
            self.reachable_exits
        }
    }

    pub(super) fn build_launch_request(
        &self,
        req: &ExecuteRequest,
        admitted: &AdmittedLaunch,
        one_shot: bool,
        extra_env: Vec<(String, String)>,
    ) -> LaunchRequest {
        LaunchRequest {
            runtime: admitted.runtime,
            executable: admitted.executable.clone(),
            command: req.command.clone(),
            cwd: admitted.cwd.clone(),
            env: admitted.env.clone(),
            extra_env,
            stdin: req.stdin.clone(),
            login: req.login,
            options: req.options.clone(),
            reachable_exits: self.effective_exits(one_shot),
            spill_dir: self.spill_dir.clone(),
            stdout_tap: self.stdout_tap.clone(),
            stderr_tap: self.stderr_tap.clone(),
        }
    }

    pub(super) async fn stop_for_shutdown(handle: &Arc<ProcessHandle>) -> StopResult {
        let result = handle.stop(KillReason::Shutdown, 0).await;
        let _ = tokio::time::timeout(
            Duration::from_millis(EXIT_DRAIN_HARD_CAP_MS + KILL_GRACE_MS),
            handle.wait_settled(),
        )
        .await;
        result
    }

    /// Gracefully cancel the session, stop all in-flight foreground commands, residual
    /// foreground Job Object descendants, and all registered background/handed-off jobs,
    /// and flush all queued audit writes.
    pub async fn close(&self) {
        self.shutdown.cancel();
        self.tracked_handles.close().await;

        // Stop already registered jobs while waiting for launches that are still between
        // process creation and registry publication. A second sweep catches a launch that
        // publishes after the first sweep has taken its snapshot.
        let (_, launch_guard) =
            tokio::join!(self.jobs.kill_all_jobs(), self.background_launches.write());
        drop(launch_guard);
        tokio::join!(self.jobs.kill_all_jobs(), self.verify_slots.wait_idle());
        flush_session_audits().await;
    }
}

impl Drop for ExecutionService {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
