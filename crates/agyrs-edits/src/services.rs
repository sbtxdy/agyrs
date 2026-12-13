//! Session services and request-scoped limits used by the edit transaction.

use agyrs_core::process::ExecOutput;
use agyrs_verify::{ExecutedVerify, execute_and_prepare_verify, prepare_executed_verify};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Instant;

pub struct VerifyRequest<'a> {
    pub shell: Option<crate::VerifyShell>,
    pub foreground_wait_ms: Option<u64>,
    pub command: &'a str,
    pub cwd: &'a Path,
    /// Includes time already spent planning and committing the edit, and any executor queue.
    pub deadline: Instant,
    pub max_bytes: usize,
    pub retain_log: bool,
}

pub trait VerifyLogHandle: Send {
    fn retain(self: Box<Self>) -> String;
}

pub struct VerifyResult {
    pub job_id: Option<String>,
    pub executed: ExecutedVerify,
    pub log_id: Option<String>,
    pub pending_log: Option<Box<dyn VerifyLogHandle>>,
    pub capture_truncated: bool,
}

impl VerifyResult {
    pub(crate) fn take_log_id(&mut self) -> Option<String> {
        if let Some(id) = self.log_id.take() {
            return Some(id);
        }
        self.pending_log.take().map(VerifyLogHandle::retain)
    }
}

pub trait VerifyRunner: Send + Sync {
    /// Only a session with a reachable job_wait can return an unfinished verification.
    fn can_handoff(&self) -> bool {
        false
    }

    /// Return after subprocess cleanup so the caller can safely restore committed files.
    fn run<'a>(
        &'a self,
        request: VerifyRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>>;
}

#[derive(Clone, Copy)]
pub struct EditServices<'a> {
    pub capture_inventory: Option<fn(&Path) -> Vec<u8>>,
    pub verify_runner: Option<&'a dyn VerifyRunner>,
    pub log_read_enabled: bool,
    pub extra_read_only_dirs: &'a [PathBuf],
    pub extra_writable_dirs: &'a [PathBuf],
    pub entered_at: Option<Instant>,
    pub command_execution_allowed: bool,
    pub lock_diagnostics: Option<&'a dyn LockDiagnostics>,
    pub cancel: Option<&'a tokio_util::sync::CancellationToken>,
}

impl Default for EditServices<'_> {
    fn default() -> Self {
        Self {
            capture_inventory: None,
            verify_runner: None,
            log_read_enabled: false,
            extra_read_only_dirs: &[],
            extra_writable_dirs: &[],
            entered_at: None,
            command_execution_allowed: true,
            lock_diagnostics: None,
            cancel: None,
        }
    }
}

pub struct LockOwner {
    pub pid: u32,
    pub process_name: String,
    pub job_id: Option<String>,
}

pub trait LockDiagnostics: Send + Sync {
    fn owners<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Vec<LockOwner>> + Send + 'a>>;
}

pub fn check_execution_permission(
    command_execution_allowed: bool,
    dry_run: bool,
    verify_or_cwd_present: bool,
    format_requested: bool,
) -> Option<agyrs_core::ToolOutput> {
    if command_execution_allowed || dry_run || (!verify_or_cwd_present && !format_requested) {
        return None;
    }
    let detail = if verify_or_cwd_present && format_requested {
        "Remove verify, verify_cwd, and format or enable exec, exec_batch, or job_start."
    } else if format_requested {
        "Remove format or enable exec, exec_batch, or job_start."
    } else {
        "Remove verify and verify_cwd or enable exec, exec_batch, or job_start."
    };
    Some(crate::types::with_edit_state(
        agyrs_core::ToolOutput::err(format!(
            "{} Command execution is disabled for this tool selection. {detail}",
            crate::types::EditEffects::None.text_tag()
        )),
        crate::types::EditEffects::None,
        if verify_or_cwd_present {
            crate::types::VerifyStatus::Skipped
        } else {
            crate::types::VerifyStatus::NotRun
        },
    ))
}

pub fn check_verify_handoff(
    verify: Option<&crate::VerifySpec>,
    dry_run: bool,
    can_handoff: bool,
) -> Option<agyrs_core::ToolOutput> {
    if dry_run || can_handoff || verify?.foreground_wait_ms.is_none() {
        return None;
    }
    Some(crate::without_edits(
        agyrs_core::ToolOutput::err(
            "verify_foreground_wait_ms requires job_wait. Omit it for synchronous verification. [effects: none]",
        ),
        true,
    ))
}

pub(crate) struct LocalVerifyRunner;

impl VerifyRunner for LocalVerifyRunner {
    fn run<'a>(
        &'a self,
        request: VerifyRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
        Box::pin(async move {
            let remaining = request.deadline.saturating_duration_since(Instant::now());
            let timeout_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            let executed = if timeout_ms == 0 {
                prepare_executed_verify(
                    request.command,
                    ExecOutput {
                        exit_code: None,
                        stdout: String::new(),
                        stderr: String::new(),
                        timed_out: true,
                        error: None,
                    },
                    0,
                    request.max_bytes,
                )
            } else {
                execute_and_prepare_verify(
                    request.command,
                    request.cwd,
                    timeout_ms,
                    request.max_bytes,
                )
                .await
            };
            VerifyResult {
                executed,
                job_id: None,
                log_id: None,
                pending_log: None,
                capture_truncated: false,
            }
        })
    }
}
