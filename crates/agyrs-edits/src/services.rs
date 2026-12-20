//! Session services and request-scoped limits used by the edit transaction.

use agyrs_core::paths::{canonicalize_best_effort, rel_posix_under, short_str_hash};
use agyrs_core::process::ExecOutput;
use agyrs_verify::{ExecutedVerify, execute_and_prepare_verify, prepare_executed_verify};
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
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
    /// Declared roots select the journal and its relative directory policy only.
    pub checkpoint_roots: &'a [PathBuf],
    pub sessions: Option<&'a crate::WorkspaceSessions>,
    pub entered_at: Option<Instant>,
    pub command_execution_allowed: bool,
    /// Whether the result is serialized as an MCP JSON-RPC response.
    pub mcp_response: bool,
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
            checkpoint_roots: &[],
            sessions: None,
            entered_at: None,
            command_execution_allowed: true,
            mcp_response: false,
            lock_diagnostics: None,
            cancel: None,
        }
    }
}

type ScopeLease = Box<dyn Send + Sync>;
type DefaultScopeGuard = Arc<dyn Fn(&Path) -> Result<Option<ScopeLease>, String> + Send + Sync>;

#[derive(Default)]
pub struct WorkspaceSessions {
    pub(crate) roots: Arc<Mutex<BTreeMap<PathBuf, BTreeSet<String>>>>,
    default_guard: Mutex<Option<DefaultScopeGuard>>,
    leases: Mutex<Vec<ScopeLease>>,
}

impl std::fmt::Debug for WorkspaceSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceSessions")
            .field("root_count", &self.roots.lock().len())
            .finish_non_exhaustive()
    }
}

impl WorkspaceSessions {
    /// A resident may receive a write before its host's SessionStart hook.
    pub fn set_default_scope_guard(&self, guard: Option<DefaultScopeGuard>) {
        *self.default_guard.lock() = guard;
    }

    /// Share live host registrations, but keep temporary journal reservations
    /// until this request and its post-call discovery update have finished.
    pub fn for_request(self: &Arc<Self>) -> Arc<Self> {
        let Some(guard) = self.default_guard.lock().clone() else {
            return Arc::clone(self);
        };
        Arc::new(Self {
            roots: Arc::clone(&self.roots),
            default_guard: Mutex::new(Some(guard)),
            leases: Mutex::default(),
        })
    }

    /// Root discovery succeeded but no exclusive process could be identified.
    /// A later verified registration can fill an empty set. Root-only messages
    /// must never replace an existing binding.
    pub fn mark_ambiguous(&self, root: &Path) {
        let root = canonicalize_best_effort(root);
        self.roots.lock().entry(root).or_default();
    }

    pub fn registered_roots(&self) -> Vec<PathBuf> {
        self.roots.lock().keys().cloned().collect()
    }

    pub fn register_workspace_session(&self, root: &Path, session_id: &str) {
        let root = canonicalize_best_effort(root);
        let id = session_id.trim();
        let mut roots = self.roots.lock();
        if id.is_empty() {
            roots.remove(&root);
        } else {
            let sessions = roots.entry(root).or_default();
            // Keep a bounded sample for the ambiguity message. Never evict a
            // competing ID and silently return to an apparently unique owner.
            if sessions.len() < 4 {
                sessions.insert(id.to_owned());
            }
        }
    }

    pub fn snapshot(&self) -> BTreeMap<PathBuf, BTreeSet<String>> {
        self.roots.lock().clone()
    }

    pub fn resolve(&self, root: &Path, explicit: Option<&str>) -> Result<String, String> {
        if let Some(session) = explicit.map(str::trim).filter(|id| !id.is_empty()) {
            return Ok(session.to_owned());
        }
        if let Some(session) = environment_session_id() {
            return Ok(session);
        }
        let roots = self.roots.lock();
        let Some((workspace, ids)) = roots
            .iter()
            .filter(|(path, _)| rel_posix_under(path, root).is_some())
            .max_by_key(|(path, _)| path.components().count())
        else {
            drop(roots);
            let guard = self.default_guard.lock().clone();
            if let Some(check) = guard
                && let Some(lease) = check(root)?
            {
                self.leases.lock().push(lease);
            }
            return Ok("default".to_owned());
        };
        if ids.len() == 1 {
            return Ok(ids.first().expect("a single session").clone());
        }
        let detail = if ids.is_empty() {
            "No exclusive host among matching servers.".to_owned()
        } else {
            let hashes = ids
                .iter()
                .map(|id| short_str_hash(id))
                .collect::<Vec<_>>()
                .join(", ");
            format!("Registered session hashes (sample, for reference only): {hashes}.")
        };
        Err(format!(
            "Ambiguous checkpoint session for {}. {detail} Specify session_id (CLI --session-id) using the current full ID from CODEX_THREAD_ID, Antigravity conversationId or AGYRS_SESSION_ID. [effects: none]",
            workspace.display()
        ))
    }
}

fn sanitize_env_session_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    (!id.is_empty() && !id.chars().any(char::is_control)).then(|| id.to_owned())
}

pub fn environment_session_id() -> Option<String> {
    // Keep `agyrs-edits` unit tests hermetic when `cargo test` runs inside a Codex or
    // Antigravity host that exports CODEX_THREAD_ID / AGYRS_SESSION_ID.
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        ["CODEX_THREAD_ID", "AGYRS_SESSION_ID"]
            .into_iter()
            .find_map(|key| {
                let value = std::env::var(key).ok()?;
                sanitize_env_session_id(&value)
            })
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

#[cfg(test)]
mod tests {
    use super::sanitize_env_session_id;

    #[test]
    fn sanitize_env_session_id_trims_and_rejects_control_chars() {
        assert_eq!(
            sanitize_env_session_id("  sess-1  ").as_deref(),
            Some("sess-1")
        );
        assert_eq!(sanitize_env_session_id("   "), None);
        assert_eq!(sanitize_env_session_id("bad\nid"), None);
    }
}
