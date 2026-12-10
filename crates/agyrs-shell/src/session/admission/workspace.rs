//! Default workspace directory provider abstraction and preflight working directory
//! resolution across Windows and MSYS2 drive paths.

use super::{AdmissionAuditCtx, AdmissionOutcome};
use crate::exec::{PreflightError, normalize_windows_cwd};
use crate::shared::win_path::{
    is_drive_relative, is_msys_drive_path, is_network_path, is_self_contained_windows_cwd,
};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

pub type WorkspaceFuture<'a> =
    Pin<Box<dyn Future<Output = Result<WorkspaceDefault, WorkspaceError>> + Send + 'a>>;

/// Default workspace directory resolution result decoupled from MCP transport.
#[derive(Debug, Clone)]
pub struct WorkspaceDefault {
    pub path: PathBuf,
    pub fallback_reason: Option<String>,
    pub configured: bool,
    pub cwd_required: bool,
    pub warn_fallback: bool,
    pub freshly_verified: bool,
}

/// Errors returned while resolving a session's default workspace directory.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorkspaceError {
    #[error("workspace resolution timed out")]
    Timeout,
    #[error("workspace resolution cancelled")]
    Cancelled,
    #[error("session closed during workspace resolution")]
    Closed,
}

/// Protocol-agnostic default workspace directory provider implemented by Tier 6 MCP workspace
/// resolution or static CLI/test providers.
pub trait WorkspaceProvider: Send + Sync {
    fn resolve_default(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> WorkspaceFuture<'_>;

    /// Resolve the default workspace using local-only policy (never issuing client `roots/list`),
    /// while preserving `cwd_required`, `fallback_reason`, and fallback warning deduplication.
    fn resolve_default_no_roots(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> WorkspaceFuture<'_> {
        self.resolve_default(timeout, cancel, shutdown)
    }
}

/// Simple static workspace provider for one-shot CLI execution and unit tests.
#[derive(Debug, Clone)]
pub struct StaticWorkspaceProvider {
    default: WorkspaceDefault,
}

impl StaticWorkspaceProvider {
    /// Create a provider returning `path` with no fallback warning and `cwd_required: false`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            default: WorkspaceDefault {
                path: path.into(),
                fallback_reason: None,
                configured: false,
                cwd_required: false,
                warn_fallback: false,
                freshly_verified: false,
            },
        }
    }

    /// Create a provider anchored at the process's current working directory.
    pub fn current_dir() -> Self {
        let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(r"C:\"));
        Self::new(dir)
    }

    /// Create a provider returning an explicit [`WorkspaceDefault`] (useful for testing
    /// `CWD_REQUIRED` and fallback warnings).
    #[cfg(test)]
    pub fn with_default(default: WorkspaceDefault) -> Self {
        Self { default }
    }
}

impl WorkspaceProvider for StaticWorkspaceProvider {
    fn resolve_default(
        &self,
        _timeout: Duration,
        cancel: CancellationToken,
        shutdown: CancellationToken,
    ) -> WorkspaceFuture<'_> {
        let default = self.default.clone();
        Box::pin(async move {
            if shutdown.is_cancelled() {
                return Err(WorkspaceError::Closed);
            }
            if cancel.is_cancelled() {
                return Err(WorkspaceError::Cancelled);
            }
            Ok(default)
        })
    }
}

pub(crate) fn posix_system_dir_hint(raw_cwd: Option<&str>) -> Option<&'static str> {
    let trimmed = raw_cwd?.trim();
    let rest = trimmed.strip_prefix('/')?;
    let first = rest.split('/').next()?;
    if matches!(
        first,
        "usr" | "bin" | "etc" | "home" | "var" | "opt" | "dev"
    ) {
        Some(
            "Use cygpath -w inside Git Bash to find the Windows path for this POSIX directory, then use that path as cwd.",
        )
    } else {
        None
    }
}

fn map_preflight_cwd_err(
    ctx: &AdmissionAuditCtx<'_>,
    raw: &str,
    err: PreflightError,
) -> AdmissionOutcome {
    match err {
        PreflightError::InvalidCwd { cwd, message, hint } => {
            ctx.reject_invalid_cwd(&cwd, &message, &hint)
        }
        other => ctx.reject_invalid_cwd(raw, &other.to_string(), other.hint()),
    }
}

pub(super) async fn resolve_cwd_stage(
    ctx: &mut AdmissionAuditCtx<'_>,
    workspace: &dyn WorkspaceProvider,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> Result<(PathBuf, String, bool), AdmissionOutcome> {
    let raw_cwd = ctx.req.cwd.as_deref();
    let trimmed = raw_cwd.map(str::trim).unwrap_or("");
    let raw_input = raw_cwd.unwrap_or("");

    // Self-contained Windows paths (drive paths, MSYS `/x/...`, UNC, `/tmp`, `~`, bare `D:`)
    // and invalid drive-relative paths (`D:subdir`) do not need workspace base.
    if !trimmed.is_empty()
        && (is_self_contained_windows_cwd(raw_input)
            || is_msys_drive_path(trimmed)
            || is_drive_relative(trimmed))
    {
        let resolved = normalize_windows_cwd(raw_input, None)
            .map_err(|err| map_preflight_cwd_err(ctx, raw_input, err))?;
        let display = resolved.to_string_lossy().into_owned();
        return Ok((resolved, display, false));
    }

    // Omitted, relative, or root-relative cwd requires the session default workspace base.
    let ws_budget = ctx.remaining_budget();
    if ws_budget.is_zero() {
        return Err(ctx.reject_preflight_timeout(ctx.foreground_budget_ms, ctx.elapsed_ms()));
    }
    let ws_fut = if ctx.req.no_roots {
        workspace.resolve_default_no_roots(ws_budget, cancel.clone(), shutdown.clone())
    } else {
        workspace.resolve_default(ws_budget, cancel.clone(), shutdown.clone())
    };
    let ws = match ws_fut.await {
        Ok(ws) => ws,
        Err(WorkspaceError::Closed) => {
            return Err(
                ctx.reject_closed("The server session ended before this command could start.")
            );
        }
        Err(WorkspaceError::Cancelled) => return Err(ctx.reject_cancelled()),
        Err(WorkspaceError::Timeout) => {
            return Err(ctx.reject_preflight_timeout(ctx.foreground_budget_ms, ctx.elapsed_ms()));
        }
    };

    if ws.cwd_required {
        return Err(ctx.reject_cwd_required(ws.fallback_reason.as_deref()));
    }

    let resolved = normalize_windows_cwd(raw_input, Some(&ws.path))
        .map_err(|err| map_preflight_cwd_err(ctx, raw_input, err))?;
    let display = resolved.to_string_lossy().into_owned();
    if ws.warn_fallback
        && let Some(ref reason) = ws.fallback_reason
    {
        let base_kind = if ws.configured {
            "AGYRS_SHELL_DEFAULT_CWD"
        } else {
            "the server working directory"
        };
        ctx.warnings.push(format!(
            "{reason} Using {base_kind} as the base; resolved cwd: {display}"
        ));
    }

    let cwd_verified = trimmed.is_empty() && ws.freshly_verified && !is_network_path(&display);
    Ok((resolved, display, cwd_verified))
}
