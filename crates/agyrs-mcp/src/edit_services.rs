//! Session services shared by code tool dispatch, local CLI edits and IPC.

use crate::protocol::ToolCallOverrides;
use agyrs_analyze::WorktreeEvidence;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_edits::verify_delta::{Report, report_run_with_snapshot};
use agyrs_edits::{ApplyEditsRequest, EditServices as EditBindings, MutationSet};
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use tokio_util::sync::CancellationToken;

/// Platform/session backend injected by host crates (such as `agyrs-app` on Windows)
/// without coupling `agyrs-mcp` to terminal or Win32 crates.
pub trait EditSessionBackend: Send + Sync {
    fn can_handoff(&self) -> bool {
        false
    }

    fn run_verify<'a>(
        &'a self,
        req: agyrs_edits::VerifyRequest<'a>,
        standalone: bool,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = agyrs_edits::VerifyResult> + Send + 'a>>;

    fn lock_owners<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Vec<agyrs_edits::LockOwner>> + Send + 'a>>;
}

#[derive(Clone)]
struct BoundBackend {
    backend: Arc<dyn EditSessionBackend>,
    cancel: CancellationToken,
}

impl agyrs_edits::LockDiagnostics for BoundBackend {
    fn owners<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Vec<agyrs_edits::LockOwner>> + Send + 'a>> {
        self.backend.lock_owners(path)
    }
}

impl agyrs_edits::VerifyRunner for BoundBackend {
    fn can_handoff(&self) -> bool {
        self.backend.can_handoff()
    }

    fn run<'a>(
        &'a self,
        req: agyrs_edits::VerifyRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = agyrs_edits::VerifyResult> + Send + 'a>> {
        self.backend.run_verify(req, false, self.cancel.clone())
    }
}

#[derive(Clone)]
pub struct EditServices {
    backend: Option<BoundBackend>,
    command_execution_allowed: bool,
    log_read_enabled: bool,
    read_only_dirs: Arc<[PathBuf]>,
}

impl Default for EditServices {
    fn default() -> Self {
        Self {
            backend: None,
            command_execution_allowed: true,
            log_read_enabled: false,
            read_only_dirs: Arc::default(),
        }
    }
}

impl EditServices {
    pub fn with_backend(
        backend: Arc<dyn EditSessionBackend>,
        can_execute: bool,
        can_read_log: bool,
    ) -> Self {
        Self {
            backend: Some(BoundBackend {
                backend,
                cancel: CancellationToken::new(),
            }),
            command_execution_allowed: can_execute,
            log_read_enabled: can_read_log,
            read_only_dirs: Arc::default(),
        }
    }

    pub fn with_read_only_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.read_only_dirs = dirs.into();
        self
    }

    pub(crate) fn read_only_dirs(&self) -> &[PathBuf] {
        &self.read_only_dirs
    }

    pub fn with_command_execution(mut self, allowed: bool) -> Self {
        self.command_execution_allowed = allowed;
        self
    }

    pub fn command_execution_allowed(&self) -> bool {
        self.command_execution_allowed
    }

    pub(crate) fn can_handoff(&self) -> bool {
        self.backend
            .as_ref()
            .is_some_and(|b| b.backend.can_handoff())
    }

    fn bindings<'a>(
        &'a self,
        entered_at: Instant,
        read_only_dirs: &'a [PathBuf],
        writable_dirs: &'a [PathBuf],
        call: Option<&'a ToolCallOverrides>,
    ) -> EditBindings<'a> {
        EditBindings {
            capture_inventory: Some(capture_inventory),
            verify_runner: self
                .backend
                .as_ref()
                .map(|b| b as &dyn agyrs_edits::VerifyRunner),
            entered_at: Some(entered_at),
            log_read_enabled: self.log_read_enabled,
            extra_read_only_dirs: read_only_dirs,
            extra_writable_dirs: writable_dirs,
            checkpoint_roots: call.map_or(&[], |c| c.client_workspace_roots.as_slice()),
            sessions: call.and_then(|c| c.sessions.as_deref()),
            command_execution_allowed: self.command_execution_allowed,
            mcp_response: call.is_some_and(|c| c.mcp_response),
            lock_diagnostics: self
                .backend
                .as_ref()
                .map(|b| b as &dyn agyrs_edits::LockDiagnostics),
            cancel: call.and_then(|c| c.cancel.as_ref()),
        }
    }

    pub async fn apply(
        &self,
        args: impl std::borrow::BorrowMut<Value>,
        cwd: &Path,
        config: ToolRuntimeConfig,
        analyzer: Arc<dyn AstAnalyzer>,
        call: ToolCallOverrides,
    ) -> ToolOutput {
        self.apply_with_mutation(args, cwd, config, analyzer, call)
            .await
            .0
    }

    pub async fn apply_with_mutation(
        &self,
        mut args: impl std::borrow::BorrowMut<Value>,
        cwd: &Path,
        config: ToolRuntimeConfig,
        analyzer: Arc<dyn AstAnalyzer>,
        call: ToolCallOverrides,
    ) -> (ToolOutput, MutationSet) {
        ensure_verify_delta_snapshot_provider();
        let args = args.borrow_mut();
        inject_session_id(args, call.session_id.as_deref());
        let cancel = call.cancel.clone();
        let services = {
            let mut services = self.clone();
            if let (Some(bound), Some(c)) = (&mut services.backend, cancel.as_ref()) {
                bound.cancel = c.clone();
            }
            services
        };
        let writable_dirs =
            crate::protocol::sibling_workspace_roots(cwd, &call.client_workspace_roots);
        agyrs_edits::run_apply_edits_with_services_and_mutation(
            args,
            cwd,
            config,
            Some(analyzer),
            services.bindings(
                call.entered_at.unwrap_or_else(Instant::now),
                services.read_only_dirs(),
                &writable_dirs,
                Some(&call),
            ),
        )
        .await
    }

    pub async fn checkpoint(
        &self,
        args: Value,
        cwd: &Path,
        config: ToolRuntimeConfig,
        call: ToolCallOverrides,
    ) -> ToolOutput {
        self.checkpoint_with_mutation(args, cwd, config, call)
            .await
            .0
    }

    pub async fn checkpoint_with_mutation(
        &self,
        mut args: Value,
        cwd: &Path,
        config: ToolRuntimeConfig,
        call: ToolCallOverrides,
    ) -> (ToolOutput, MutationSet) {
        ensure_verify_delta_snapshot_provider();
        inject_session_id(&mut args, call.session_id.as_deref());
        let writable_dirs =
            crate::protocol::sibling_workspace_roots(cwd, &call.client_workspace_roots);
        if args.get("action").and_then(Value::as_str) == Some("rollback") {
            return self
                .bindings(
                    call.entered_at.unwrap_or_else(Instant::now),
                    self.read_only_dirs(),
                    &writable_dirs,
                    Some(&call),
                )
                .run_checkpoint_with_mutation(args, cwd, config)
                .await;
        }
        let lock_diagnostics = self
            .backend
            .as_ref()
            .map(|b| b as &dyn agyrs_edits::LockDiagnostics);
        if args.get("action").and_then(Value::as_str) != Some("mark") {
            return agyrs_edits::run_checkpoint_with_services_and_mutation(
                args,
                cwd,
                config,
                &writable_dirs,
                lock_diagnostics,
            )
            .await;
        }
        agyrs_edits::run_checkpoint_with_evidence_and_mutation(
            args,
            cwd,
            config,
            &writable_dirs,
            lock_diagnostics,
            Some(capture_inventory),
        )
        .await
    }

    pub(crate) async fn standalone_verify(
        &self,
        command: &str,
        cwd: &Path,
        record: bool,
        session_id: Option<&str>,
        config: agyrs_verify::StandaloneVerifyConfig,
    ) -> ToolOutput {
        ensure_verify_delta_snapshot_provider();
        if !self.command_execution_allowed {
            return ToolOutput::err(
                "Standalone verify is disabled on this server (--profile code / read-only). [effects: none]"
                    .to_string(),
            );
        }
        if !record && self.backend.is_none() {
            return agyrs_verify::run_standalone_verify(command, cwd, config).await;
        }
        let mut receipt = None;
        let mut out = agyrs_verify::runner::run_standalone_verify_with(
            command,
            cwd,
            config,
            async |command, cwd, timeout_ms, max_bytes| {
                let capture = if record {
                    Some(
                        agyrs_edits::verify_delta::Recording::begin(
                            cwd, session_id, command, "bash", cwd,
                        )
                        .await,
                    )
                } else {
                    None
                };
                let (mut executed, truncated) = if let Some(bound) = &self.backend {
                    let result = bound
                        .backend
                        .run_verify(
                            agyrs_edits::VerifyRequest {
                                shell: None,
                                foreground_wait_ms: None,
                                command,
                                cwd,
                                deadline: Instant::now()
                                    + std::time::Duration::from_millis(timeout_ms),
                                max_bytes,
                                retain_log: false,
                            },
                            true,
                            bound.cancel.clone(),
                        )
                        .await;
                    (result.executed, result.capture_truncated)
                } else {
                    (
                        agyrs_verify::execute_and_prepare_verify(
                            command, cwd, timeout_ms, max_bytes,
                        )
                        .await,
                        false,
                    )
                };
                if let Some(capture) = capture {
                    receipt = Some(match capture {
                        Ok(handle) => {
                            handle
                                .finish(agyrs_verify::delta::observe(&executed, truncated))
                                .await
                        }
                        Err(err) => Err(err),
                    });
                }
                executed.capture_truncated = truncated;
                executed
            },
        )
        .await;
        if let Some(receipt) = receipt {
            let status = receipt.unwrap_or_else(|_| "unavailable".to_owned());
            out.text.insert_str(0, &format!("verify_delta: {status}\n"));
            out = agyrs_core::budget::clamp_output_to_bytes(out, config.max_bytes);
        }
        out
    }

    pub(crate) async fn apply_request_with_mutation(
        &self,
        request: ApplyEditsRequest,
        cwd: &Path,
        config: ToolRuntimeConfig,
        read_only_dirs: &[PathBuf],
        writable_dirs: &[PathBuf],
        entered_at: Instant,
    ) -> (ToolOutput, MutationSet) {
        ensure_verify_delta_snapshot_provider();
        let read_only_dirs = [self.read_only_dirs(), read_only_dirs].concat();
        agyrs_edits::run_apply_edits_request_with_services_and_mutation(
            request,
            cwd,
            config,
            Some(Arc::new(agyrs_outline::TreeSitterAstAnalyzer)),
            self.bindings(entered_at, &read_only_dirs, writable_dirs, None),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn apply_request_with_cancel(
        &self,
        request: ApplyEditsRequest,
        cwd: &Path,
        config: ToolRuntimeConfig,
        analyzer: Arc<dyn AstAnalyzer>,
        call: &ToolCallOverrides,
    ) -> ToolOutput {
        self.apply_request_with_cancel_and_mutation(request, cwd, config, analyzer, call)
            .await
            .0
    }

    pub(crate) async fn apply_request_with_cancel_and_mutation(
        &self,
        mut request: ApplyEditsRequest,
        cwd: &Path,
        config: ToolRuntimeConfig,
        analyzer: Arc<dyn AstAnalyzer>,
        call: &ToolCallOverrides,
    ) -> (ToolOutput, MutationSet) {
        ensure_verify_delta_snapshot_provider();
        if request
            .session_id
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
            && let Some(sid) = call
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            request.session_id = Some(sid.to_string());
        }
        let mut services = self.clone();
        if let (Some(bound), Some(c)) = (&mut services.backend, call.cancel.as_ref()) {
            bound.cancel = c.clone();
        }
        let writable_dirs =
            crate::protocol::sibling_workspace_roots(cwd, &call.client_workspace_roots);
        agyrs_edits::run_apply_edits_request_with_services_and_mutation(
            request,
            cwd,
            config,
            Some(analyzer),
            services.bindings(
                call.entered_at.unwrap_or_else(Instant::now),
                services.read_only_dirs(),
                &writable_dirs,
                Some(call),
            ),
        )
        .await
    }
}

fn capture_inventory(root: &Path) -> Vec<u8> {
    serde_json::to_vec(&agyrs_analyze::capture_worktree_evidence(root, &|| false))
        .unwrap_or_default()
}

#[cfg(test)]
thread_local! {
    pub(crate) static SNAPSHOT_CAPTURES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn worktree_snapshot(root: &Path) -> WorktreeEvidence {
    #[cfg(test)]
    SNAPSHOT_CAPTURES.set(SNAPSHOT_CAPTURES.get() + 1);
    agyrs_analyze::capture_worktree_evidence(root, &|| false)
}

fn worktree_snapshot_files(root: &Path) -> Option<BTreeMap<String, String>> {
    complete_files(worktree_snapshot(root))
}

fn complete_files(evidence: WorktreeEvidence) -> Option<BTreeMap<String, String>> {
    (!evidence.partial).then_some(evidence.files)
}

/// Bounded, current workspace evidence for retained diagnostic logs. Paths are matched
/// against the inventory rather than opened based on untrusted compiler output.
pub fn diagnostic_files(root: &Path, cwd: &Path, diagnostics: &[String]) -> Value {
    diagnostic_snapshot(root, cwd, diagnostics).1
}

/// Read a linked verification and diagnostic files from one bounded worktree scan.
/// Unreadable history leaves the diagnostic files available to the log reader.
pub fn diagnostic_files_for_run(
    root: &Path,
    cwd: &Path,
    diagnostics: &[String],
    session_id: &str,
    current_id: &str,
) -> (Value, Option<Report>) {
    let (report, files) = report_run_with_snapshot(root, session_id, current_id, |canonical| {
        diagnostic_snapshot(canonical, cwd, diagnostics)
    });
    (files, report.ok())
}

fn diagnostic_snapshot(
    root: &Path,
    cwd: &Path,
    diagnostics: &[String],
) -> (Option<BTreeMap<String, String>>, Value) {
    let evidence = worktree_snapshot(root);
    // A canonical workspace can be paired with an 8.3 command directory.
    // Expand only the trusted directory, never a path from compiler output.
    let expanded_cwd = agyrs_core::paths::expand_windows_short_names(cwd.to_owned());
    let relative = |path: &Path| {
        agyrs_core::paths::rel_posix_under(root, path).or_else(|| {
            if expanded_cwd == cwd {
                return None;
            }
            let suffix = path.strip_prefix(cwd).ok()?;
            agyrs_core::paths::rel_posix_under(root, &expanded_cwd.join(suffix))
        })
    };
    let paths = diagnostics
        .iter()
        .flat_map(|diagnostic| diagnostic.lines())
        .filter_map(|line| {
            // Compilers can emit command-relative or workspace-relative paths.
            // Only attribute a line when all inventory matches agree.
            let mut matches = agyrs_verify::diagnostic_locations(line)
                .into_iter()
                .flat_map(|(raw, _)| {
                    [cwd, root]
                        .into_iter()
                        .filter_map(move |base| relative(&base.join(&raw)))
                })
                .filter_map(|path| evidence.files.get_key_value(&path));
            let first = matches.next()?;
            matches.all(|other| first.0 == other.0).then_some(first)
        })
        .collect::<std::collections::BTreeSet<_>>();
    let files: Vec<_> = paths
        .into_iter()
        .take(8)
        .map(|(path, digest)| {
            serde_json::json!({"path":path,"sha256":digest,"change":evidence.dirty.get(path)})
        })
        .collect();
    let context = serde_json::json!({"head":evidence.head,"partial":evidence.partial,"files":files,
        "dirty_count":evidence.dirty.len(),"dirty":evidence.dirty.iter().take(6).collect::<Vec<_>>()});
    (complete_files(evidence), context)
}

pub fn ensure_verify_delta_snapshot_provider() {
    agyrs_edits::verify_delta::register_snapshot_provider(worktree_snapshot_files);
}

pub(crate) fn inject_session_id(args: &mut Value, session_id: Option<&str>) {
    if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty())
        && let Some(obj) = args.as_object_mut()
        && obj.get("session_id").is_none_or(Value::is_null)
    {
        obj.insert("session_id".to_string(), Value::String(sid.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_bindings_keep_mcp_response_mode() {
        let call = ToolCallOverrides {
            mcp_response: true,
            ..Default::default()
        };
        let services = EditServices::default();
        let bindings = services.bindings(Instant::now(), &[], &[], Some(&call));
        assert!(bindings.mcp_response);
    }

    #[tokio::test]
    async fn request_apply_enforces_service_read_only_dirs() {
        let root =
            std::env::temp_dir().join(format!("agyrs-edit-service-ro-{}", std::process::id()));
        let protected = root.join("protected");
        std::fs::create_dir_all(&protected).unwrap();
        let target = protected.join("created.txt");
        let request = ApplyEditsRequest {
            edits: vec![agyrs_edits::FileEditInput {
                path: "protected/created.txt".into(),
                create: Some("content".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let out = EditServices::default()
            .with_read_only_dirs(vec!["protected".into()])
            .apply_request_with_cancel(
                request,
                &root,
                ToolRuntimeConfig::default(),
                Arc::new(agyrs_outline::TreeSitterAstAnalyzer),
                &ToolCallOverrides::default(),
            )
            .await;
        assert!(
            out.is_error && out.text.contains("read-only"),
            "{}",
            out.text
        );
        assert!(!target.exists());
        std::fs::remove_dir(&protected).unwrap();
        std::fs::remove_dir(&root).unwrap();
    }

    #[tokio::test]
    async fn cancelled_checkpoint_rollback_reports_no_disk_effects() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (out, changed) = EditServices::default()
            .checkpoint_with_mutation(
                serde_json::json!({"action":"rollback", "target":"initial"}),
                &std::env::temp_dir().join("agyrs-cancelled-checkpoint"),
                ToolRuntimeConfig::default()
                    .with_workspace_engine(Some(agyrs_core::workspace::WorkspaceEngine::global())),
                ToolCallOverrides {
                    cancel: Some(cancel),
                    ..Default::default()
                },
            )
            .await;
        assert!(
            out.is_error && out.text.contains("cancelled"),
            "{}",
            out.text
        );
        assert_eq!(out.structured_content.unwrap()["effects"], "none");
        assert_eq!(changed, MutationSet::default());
    }

    #[tokio::test]
    async fn standalone_verify_rejects_when_command_execution_disabled() {
        let services = EditServices::default().with_command_execution(false);
        let out = services
            .standalone_verify(
                "echo should_not_run",
                &std::env::temp_dir(),
                false,
                None,
                agyrs_verify::StandaloneVerifyConfig::default(),
            )
            .await;
        assert!(out.is_error, "{}", out.text);
        assert!(out.text.contains("[effects: none]"), "{}", out.text);
    }
}
