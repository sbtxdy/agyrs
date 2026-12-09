//! Pre-launch execution admission: workspace resolution, `CWD_REQUIRED` enforcement,
//! Windows/WSL directory normalization, runtime detection, child environment assembly,
//! Windows native switch advice, and unified session failure auditing.

mod workspace;
mod wsl;

pub(crate) use workspace::posix_system_dir_hint;
pub use workspace::{
    StaticWorkspaceProvider, WorkspaceDefault, WorkspaceError, WorkspaceFuture, WorkspaceProvider,
};

use crate::audit::{AuditRecord, flush_audit, spawn_audit_append};
use crate::env::{
    DetectError, WslContext, WslError, build_child_env, detect_bash, detect_pwsh, detect_python,
    effective_process_path, has_windowsapps_on_path,
};
use crate::exec::{PreflightError, Runtime, check_windows_cwd, check_windows_switch_warning};
use crate::jobs::AuditTarget;
use crate::session::outcomes::ExecOutcome;
use crate::shared::error_code::ErrorCode;
use crate::shared::limits::{
    CWD_PROBE_TIMEOUT_MS, DEFAULT_TIMEOUT_MS, FOREGROUND_MS, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
    QUEUE_FLOOR_MS,
};
use crate::shared::tools::ReachableExits;
use serde_json::Value;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use workspace::resolve_cwd_stage;
#[cfg(test)]
use wsl::probe_wsl_with_guard_then_fallback;
use wsl::resolve_wsl_probe;

/// Inputs required to admit one command execution.
#[derive(Debug, Clone)]
pub struct AdmissionRequest {
    pub command: String,
    pub runtime: Runtime,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
    pub run_in_background: bool,
    pub reachable_exits: ReachableExits,
    pub audit_id: String,
    pub batch_deadline: Option<Instant>,
    pub session_id: Option<u64>,
    pub no_roots: bool,
}

/// Verified execution parameters ready for process launch or FIFO queuing.
#[derive(Debug, Clone)]
pub struct AdmittedLaunch {
    pub runtime: Runtime,
    pub executable: PathBuf,
    pub cwd: PathBuf,
    pub cwd_display: String,
    pub cwd_verified: bool,
    pub wsl_context: Option<WslContext>,
    pub env: Vec<(String, String)>,
    pub path_conversion: bool,
    pub known_python_dir: Option<PathBuf>,
    pub warnings: Vec<String>,
    pub audit_id: String,
    pub requested_timeout_ms: u64,
    pub explicit_timeout: bool,
    pub foreground_budget_ms: u64,
    pub call_start: Instant,
    pub batch_deadline: Option<Instant>,
}

/// Outcome of [`admit_execution`].
#[derive(Debug)]
pub enum AdmissionOutcome {
    Admitted(Box<AdmittedLaunch>),
    Rejected(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopCause {
    Closed,
    Cancelled,
}

pub(crate) fn duration_ms(dur: Duration) -> u64 {
    dur.as_millis().min(u128::from(u64::MAX)) as u64
}

pub(crate) fn elapsed_ms_since(start: Instant) -> u64 {
    duration_ms(start.elapsed())
}

pub(crate) fn clamp_timeout_ms(raw: Option<u64>) -> u64 {
    raw.unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
}

pub(crate) fn spawn_session_audit(target: &AuditTarget, record: AuditRecord) {
    match target {
        AuditTarget::Default => spawn_audit_append(None, record),
        AuditTarget::Path(path) => spawn_audit_append(Some(path.clone()), record),
        AuditTarget::Disabled => {}
    }
}

/// Wait until all queued in-process audit writes (both Tier 4 jobs and Tier 5 session events)
/// have flushed to disk.
pub(crate) async fn flush_session_audits() {
    flush_audit().await;
}

pub(crate) fn build_exec_audit(
    audit_id: &str,
    runtime: Runtime,
    cwd: Option<&str>,
    command: &str,
    phase: &str,
) -> AuditRecord {
    AuditRecord {
        audit_id: Some(audit_id.to_string()),
        tool: Some("exec".to_string()),
        phase: Some(phase.to_string()),
        shell: Some(runtime.as_str().to_string()),
        cwd: cwd.map(str::to_string),
        command: Some(command.to_string()),
        ..AuditRecord::now_utc()
    }
}

pub(crate) fn preflight_timeout_hint(budget_ms: u64, background: bool) -> String {
    let scope = if background {
        "preflight"
    } else {
        "foreground"
    };
    format!(
        "the working directory check did not finish within the {budget_ms}ms {scope} budget, so nothing was started. A network or offline working directory is the usual cause; verify the path or re-run with a local cwd."
    )
}

/// Finalize a pre-admit or post-admit failure outcome: mark `status: "not_started"` when a
/// shared batch deadline expired first, attach admission warnings, emit an audit record, and
/// serialize to JSON.
pub(crate) fn finalize_failure_outcome(
    mut outcome: ExecOutcome,
    batch_deadline: Option<Instant>,
    call_start: Instant,
    requested_timeout_ms: u64,
    warnings: &[String],
    audit_target: &AuditTarget,
    mut audit_rec: AuditRecord,
) -> Value {
    if outcome.timed_out
        && let Some(batch_dl) = batch_deadline
    {
        let normal_dl = call_start + Duration::from_millis(requested_timeout_ms.min(FOREGROUND_MS));
        if batch_dl <= normal_dl
            && batch_dl.saturating_duration_since(Instant::now())
                <= Duration::from_millis(QUEUE_FLOOR_MS)
        {
            outcome.status = Some("not_started".to_string());
        }
    }
    if !warnings.is_empty() && outcome.warnings.is_empty() {
        outcome.warnings = warnings.to_vec();
    }
    if audit_rec.cwd.is_none() {
        audit_rec.cwd = outcome.cwd.clone();
    }
    audit_rec.error_code = outcome.error_code.map(|c| c.as_str().to_string());
    audit_rec.duration_ms = Some(outcome.duration_ms);
    audit_rec.reason = outcome.hint.clone();
    spawn_session_audit(audit_target, audit_rec);
    outcome.into_value()
}

/// Execute `make_fut` with an isolated child cancellation token that cancels immediately when
/// either `cancel` or `shutdown` triggers, without spawning background forwarding tasks.
pub(crate) async fn run_cancellable<F, T>(
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
    make_fut: impl FnOnce(CancellationToken) -> F,
) -> Result<T, StopCause>
where
    F: Future<Output = T>,
{
    if shutdown.is_cancelled() {
        return Err(StopCause::Closed);
    }
    if cancel.is_cancelled() {
        return Err(StopCause::Cancelled);
    }
    let stage_token = CancellationToken::new();
    let fut = make_fut(stage_token.clone());
    tokio::pin!(fut);
    tokio::select! {
        biased;
        () = shutdown.cancelled() => {
            stage_token.cancel();
            Err(StopCause::Closed)
        }
        () = cancel.cancelled() => {
            stage_token.cancel();
            Err(StopCause::Cancelled)
        }
        out = &mut fut => {
            if shutdown.is_cancelled() {
                Err(StopCause::Closed)
            } else if cancel.is_cancelled() {
                Err(StopCause::Cancelled)
            } else {
                Ok(out)
            }
        }
    }
}

pub(super) struct AdmissionAuditCtx<'a> {
    pub(super) req: &'a AdmissionRequest,
    audit_target: &'a AuditTarget,
    call_start: Instant,
    requested_timeout_ms: u64,
    pub(super) foreground_budget_ms: u64,
    cwd_display: Option<String>,
    pub(super) warnings: Vec<String>,
}

impl<'a> AdmissionAuditCtx<'a> {
    pub(super) fn remaining_budget(&self) -> Duration {
        Duration::from_millis(self.foreground_budget_ms).saturating_sub(self.call_start.elapsed())
    }

    pub(super) fn elapsed_ms(&self) -> u64 {
        elapsed_ms_since(self.call_start)
    }

    fn record_failure(&self, outcome: ExecOutcome, phase: &str) -> AdmissionOutcome {
        let rec = build_exec_audit(
            &self.req.audit_id,
            self.req.runtime,
            self.cwd_display.as_deref(),
            &self.req.command,
            phase,
        );
        AdmissionOutcome::Rejected(finalize_failure_outcome(
            outcome,
            self.req.batch_deadline,
            self.call_start,
            self.requested_timeout_ms,
            &self.warnings,
            self.audit_target,
            rec,
        ))
    }

    pub(super) fn reject_closed(&self, hint: &str) -> AdmissionOutcome {
        let out = ExecOutcome::server_closed(&self.req.audit_id, hint);
        self.record_failure(out, "session-closed")
    }

    pub(super) fn reject_cancelled(&self) -> AdmissionOutcome {
        let out = ExecOutcome::cancelled_before_start(&self.req.audit_id);
        self.record_failure(out, "preflight-cancelled")
    }

    pub(super) fn reject_cwd_required(&self) -> AdmissionOutcome {
        let supplied = self
            .req
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let stderr = match supplied {
            Some(s) => format!("The supplied cwd requires a workspace base: {s}"),
            None => {
                "No client workspace root is available and AGYRS_SHELL_REQUIRE_CWD=1 requires an explicit cwd."
                    .to_string()
            }
        };
        let hint = if self.req.runtime == Runtime::Wsl {
            "Pass an absolute Linux directory or Windows drive path as cwd."
        } else if supplied.is_some_and(|s| s.starts_with('/')) {
            "Use cygpath -w in Git Bash and pass the resulting absolute Windows cwd."
        } else {
            "Pass an absolute Windows cwd in this request (or configure AGYRS_SHELL_DEFAULT_CWD). The command was not started."
        };
        let out = ExecOutcome::failure(ErrorCode::CwdRequired, hint)
            .with_audit_id(&self.req.audit_id)
            .with_stderr(stderr);
        self.record_failure(out, "preflight-cwd-required")
    }

    pub(super) fn reject_invalid_cwd(
        &self,
        cwd: &str,
        message: &str,
        hint: &str,
    ) -> AdmissionOutcome {
        let out = ExecOutcome::invalid_cwd(&self.req.audit_id, cwd, message, hint);
        self.record_failure(out, "error")
    }

    pub(super) fn reject_preflight_timeout(
        &self,
        budget_ms: u64,
        duration_ms: u64,
    ) -> AdmissionOutcome {
        let timeout_ms = if self.req.run_in_background && self.req.timeout_ms.is_none() {
            0
        } else {
            self.requested_timeout_ms
        };
        let out = ExecOutcome::queue_timeout(
            &self.req.audit_id,
            duration_ms,
            0,
            timeout_ms,
            &self.warnings,
            preflight_timeout_hint(budget_ms, self.req.run_in_background),
        );
        self.record_failure(out, "preflight-timeout")
    }

    fn reject_wsl_timeout(&self) -> AdmissionOutcome {
        let hint = format!(
            "WSL startup exceeded the request budget. Run {} or allow a longer timeout.",
            Runtime::Wsl.doctor_command()
        );
        let mut out = ExecOutcome::failure(ErrorCode::WslDetectionTimeout, hint)
            .with_audit_id(&self.req.audit_id)
            .with_timing(self.elapsed_ms(), 0, self.foreground_budget_ms);
        out.timed_out = true;
        self.record_failure(out, "preflight-timeout")
    }

    fn reject_host_detect_timeout(
        &self,
        detect_start: Instant,
        detect_ms: u64,
    ) -> AdmissionOutcome {
        let code = match self.req.runtime {
            Runtime::Bash => ErrorCode::BashDetectionTimeout,
            Runtime::Pwsh => ErrorCode::PwshDetectionTimeout,
            Runtime::Python => ErrorCode::PythonDetectionTimeout,
            Runtime::Wsl => ErrorCode::WslDetectionTimeout,
        };
        let hint = if self.req.runtime == Runtime::Bash {
            "Checking Bash candidate paths did not finish in time. Verify that the Git installation and PATH directories are accessible, then retry.".to_string()
        } else {
            format!(
                "Checking {} on PATH timed out. Check PATH and retry.",
                self.req.runtime.as_str()
            )
        };
        let mut out = ExecOutcome::failure(code, hint)
            .with_audit_id(&self.req.audit_id)
            .with_timing(elapsed_ms_since(detect_start), 0, detect_ms);
        out.timed_out = true;
        self.record_failure(out, "error")
    }

    fn reject_detect_error(
        &self,
        err: DetectError,
        detect_start: Instant,
        detect_budget: Duration,
    ) -> AdmissionOutcome {
        match err {
            DetectError::Cancelled => self.reject_cancelled(),
            DetectError::Timeout { .. } => {
                self.reject_host_detect_timeout(detect_start, duration_ms(detect_budget))
            }
            DetectError::NotFound { .. } => {
                let mut hint = err.hint();
                if self.req.runtime == Runtime::Bash {
                    hint.push_str(&format!(
                        "\n3. Run {} for detailed diagnostics.",
                        Runtime::Bash.doctor_command()
                    ));
                }
                let out =
                    ExecOutcome::failure(err.error_code(), hint).with_audit_id(&self.req.audit_id);
                self.record_failure(out, "error")
            }
        }
    }
}

struct ResolvedRuntime {
    executable: PathBuf,
    wsl_context: Option<WslContext>,
    env: Vec<(String, String)>,
    path_conversion: bool,
    known_python_dir: Option<PathBuf>,
}

async fn detect_host_runtime<T, F>(
    ctx: &AdmissionAuditCtx<'_>,
    detect_start: Instant,
    detect_budget: Duration,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
    probe: impl FnOnce(CancellationToken) -> F,
) -> Result<T, AdmissionOutcome>
where
    F: Future<Output = Result<T, DetectError>>,
{
    match run_cancellable(cancel, shutdown, probe).await {
        Err(StopCause::Closed) => {
            Err(ctx.reject_closed("The server session ended during runtime detection."))
        }
        Err(StopCause::Cancelled) => Err(ctx.reject_cancelled()),
        Ok(Ok(found)) => Ok(found),
        Ok(Err(err)) => Err(ctx.reject_detect_error(err, detect_start, detect_budget)),
    }
}

async fn resolve_runtime_stage(
    ctx: &mut AdmissionAuditCtx<'_>,
    cwd_display: &mut String,
    cwd_path: &mut PathBuf,
    cwd_probe_timeout: Duration,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<ResolvedRuntime, AdmissionOutcome> {
    if ctx.req.runtime == Runtime::Wsl {
        let budget = ctx.remaining_budget();
        if budget.is_zero() {
            return Err(ctx.reject_wsl_timeout());
        }
        let session_id = ctx.req.session_id;
        let cwd_req = cwd_display.clone();
        let probe_res = run_cancellable(cancel, shutdown, |tok| async move {
            resolve_wsl_probe(session_id, &cwd_req, budget, tok).await
        })
        .await;
        return match probe_res {
            Err(StopCause::Closed) => {
                Err(ctx.reject_closed("The session ended during WSL detection."))
            }
            Err(StopCause::Cancelled) => Err(ctx.reject_cancelled()),
            Ok(Ok(probe)) => {
                *cwd_display = probe.context.linux_cwd.clone();
                *cwd_path = PathBuf::from(&probe.context.linux_cwd);
                ctx.cwd_display = Some(cwd_display.clone());
                Ok(ResolvedRuntime {
                    executable: probe.executable,
                    wsl_context: Some(probe.context),
                    env: Vec::new(),
                    path_conversion: false,
                    known_python_dir: None,
                })
            }
            Ok(Err(WslError {
                error_code: ErrorCode::Cancelled,
                ..
            })) => {
                if shutdown.is_cancelled() {
                    Err(ctx.reject_closed("The session ended during WSL detection."))
                } else {
                    Err(ctx.reject_cancelled())
                }
            }
            Ok(Err(WslError {
                error_code: ErrorCode::WslDetectionTimeout,
                ..
            })) => Err(ctx.reject_wsl_timeout()),
            Ok(Err(err)) => {
                let mut out = ExecOutcome::failure(err.error_code, err.hint)
                    .with_audit_id(&ctx.req.audit_id)
                    .with_cwd(cwd_display.as_str());
                if let Some(detail) = err.detail {
                    out.stderr = detail;
                }
                Err(ctx.record_failure(out, "error"))
            }
        };
    }

    let detect_budget = cwd_probe_timeout.min(ctx.remaining_budget());
    let detect_start = Instant::now();
    if detect_budget.is_zero() {
        return Err(ctx.reject_host_detect_timeout(detect_start, 0));
    }

    let (executable, bash_det, known_python_dir) = match ctx.req.runtime {
        Runtime::Bash => {
            let det =
                detect_host_runtime(ctx, detect_start, detect_budget, cancel, shutdown, |tok| {
                    detect_bash(false, detect_budget, tok)
                })
                .await?;
            // Opportunistically demote WindowsApps placeholder ahead of a real Python install.
            let py_dir = probe_real_python_dir_for_env(
                ctx.remaining_budget().min(Duration::from_millis(500)),
                cancel,
                shutdown,
            )
            .await;
            let exe = det.path.clone();
            (exe, Some(det), py_dir)
        }
        Runtime::Pwsh => {
            let exe =
                detect_host_runtime(ctx, detect_start, detect_budget, cancel, shutdown, |tok| {
                    detect_pwsh(false, detect_budget, tok)
                })
                .await?;
            // Opportunistically demote WindowsApps placeholder ahead of a real Python install.
            let py_dir = probe_real_python_dir_for_env(
                ctx.remaining_budget().min(Duration::from_millis(500)),
                cancel,
                shutdown,
            )
            .await;
            (exe, None, py_dir)
        }
        Runtime::Python => {
            let exe =
                detect_host_runtime(ctx, detect_start, detect_budget, cancel, shutdown, |tok| {
                    detect_python(false, detect_budget, tok)
                })
                .await?;
            let py_dir = exe.parent().map(Path::to_path_buf);
            (exe, None, py_dir)
        }
        Runtime::Wsl => unreachable!("handled above"),
    };

    let built = build_child_env(
        bash_det.as_ref(),
        known_python_dir.as_deref(),
        bash_det.is_some(),
    );
    if bash_det.is_some()
        && let Some(advice) = check_windows_switch_warning(&ctx.req.command, built.path_conversion)
    {
        ctx.warnings.push(advice);
    }
    Ok(ResolvedRuntime {
        executable,
        wsl_context: None,
        env: built.vars,
        path_conversion: built.path_conversion,
        known_python_dir,
    })
}

pub(crate) async fn probe_real_python_dir_for_env(
    budget: Duration,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Option<PathBuf> {
    if budget.is_zero()
        || cancel.is_cancelled()
        || shutdown.is_cancelled()
        || crate::shared::settings::is_windowsapps_order_kept()
    {
        return None;
    }
    let path_env = effective_process_path(false);
    if !has_windowsapps_on_path(&path_env) {
        return None;
    }
    match run_cancellable(cancel, shutdown, |tok| detect_python(false, budget, tok)).await {
        Ok(Ok(exe)) => exe.parent().map(Path::to_path_buf),
        _ => None,
    }
}

/// Admit an execution request before queuing or process launch.
///
/// Resolves workspace/CWD, detects the target runtime, constructs the sanitized child
/// environment, attaches Windows Git Bash switch advice, and (for background requests)
/// validates the working directory existence immediately.
pub async fn admit_execution(
    req: &AdmissionRequest,
    workspace: &dyn WorkspaceProvider,
    audit_target: &AuditTarget,
    cancel: CancellationToken,
    shutdown: CancellationToken,
) -> AdmissionOutcome {
    let call_start = Instant::now();
    let requested_timeout_ms = clamp_timeout_ms(req.timeout_ms);
    let mut foreground_budget_ms = requested_timeout_ms.min(FOREGROUND_MS);
    if let Some(batch_dl) = req.batch_deadline {
        foreground_budget_ms =
            foreground_budget_ms.min(duration_ms(batch_dl.saturating_duration_since(call_start)));
    }

    let mut ctx = AdmissionAuditCtx {
        req,
        audit_target,
        call_start,
        requested_timeout_ms,
        foreground_budget_ms,
        cwd_display: None,
        warnings: Vec::new(),
    };

    if shutdown.is_cancelled() {
        return ctx.reject_closed("The server session ended before this command could start.");
    }
    if cancel.is_cancelled() {
        return ctx.reject_cancelled();
    }

    let cwd_probe_ms = match req.timeout_ms {
        Some(_) => CWD_PROBE_TIMEOUT_MS.min(requested_timeout_ms),
        None => CWD_PROBE_TIMEOUT_MS,
    };
    let cwd_probe_timeout = Duration::from_millis(cwd_probe_ms);

    let (mut cwd_path, mut cwd_display, mut cwd_verified) =
        match resolve_cwd_stage(&mut ctx, workspace, &cancel, &shutdown).await {
            Ok(triple) => triple,
            Err(rejected) => return rejected,
        };
    ctx.cwd_display = Some(cwd_display.clone());

    let runtime_res = match resolve_runtime_stage(
        &mut ctx,
        &mut cwd_display,
        &mut cwd_path,
        cwd_probe_timeout,
        &cancel,
        &shutdown,
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(rejected) => return rejected,
    };

    // Background checks cwd immediately unless already freshly verified; foreground re-checks after queue wait.
    if req.run_in_background && req.runtime != Runtime::Wsl && !cwd_verified {
        let dir_start = Instant::now();
        let budget = ctx.remaining_budget();
        let budget_ms = duration_ms(budget);
        if budget.is_zero() {
            return ctx.reject_preflight_timeout(budget_ms, 0);
        }
        let check = run_cancellable(&cancel, &shutdown, |tok| {
            check_windows_cwd(&cwd_path, budget, tok)
        })
        .await;
        match check {
            Err(StopCause::Closed) => {
                return ctx
                    .reject_closed("The server session ended before this command could start.");
            }
            Err(StopCause::Cancelled) | Ok(Err(PreflightError::Cancelled)) => {
                return ctx.reject_cancelled();
            }
            Ok(Ok(_)) => cwd_verified = true,
            Ok(Err(PreflightError::Timeout)) => {
                return ctx.reject_preflight_timeout(budget_ms, elapsed_ms_since(dir_start));
            }
            Ok(Err(PreflightError::InvalidCwd { cwd, message, hint })) => {
                let eff_hint = posix_system_dir_hint(req.cwd.as_deref()).unwrap_or(&hint);
                return ctx.reject_invalid_cwd(&cwd, &message, eff_hint);
            }
        }
    }

    AdmissionOutcome::Admitted(Box::new(AdmittedLaunch {
        runtime: req.runtime,
        executable: runtime_res.executable,
        cwd: cwd_path,
        cwd_display,
        cwd_verified,
        wsl_context: runtime_res.wsl_context,
        env: runtime_res.env,
        path_conversion: runtime_res.path_conversion,
        known_python_dir: runtime_res.known_python_dir,
        warnings: ctx.warnings,
        audit_id: req.audit_id.clone(),
        requested_timeout_ms,
        explicit_timeout: req.timeout_ms.is_some(),
        foreground_budget_ms,
        call_start,
        batch_deadline: req.batch_deadline,
    }))
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
