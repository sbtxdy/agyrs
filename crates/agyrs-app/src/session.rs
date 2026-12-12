//! Unified connection lifetime. Both engines use the shell peer and its workspace resolver.
use crate::edit_backend::{windows_edit_services, windows_output_compactor};
use crate::registry::{Engine, Registry};
pub(crate) use crate::session_helpers::observe_host_exit;
use crate::session_helpers::{
    WorkerRestoreReader, build_execution_config, build_unified_capabilities, dedup_root_strings,
    format_unknown_tool_error, resolve_ambiguous_roots_guard, sync_hook_policy_for_roots,
};
use agyrs_core::limits::HostKind;
use agyrs_core::mcp_proto::DEFAULT_CACHE_TTL_MS;
use agyrs_core::paths::should_request_roots_for_args;
use agyrs_mcp::ipc::server::{IpcServerOptions, start_ipc_server_for_tools};
use agyrs_mcp::protocol::{
    CodeTools, ToolCallOverrides, parse_tool_arguments_owned, tool_result_for_host,
};
use agyrs_mcp::{detect_plugin_root_from_exe, tools::register_tools_with_services};
use agyrs_shell::mcp::{
    McpHandler, McpSession, McpSessionConfig, PeerHandle, RequestContext, RpcError, create_peer,
};
use agyrs_shell::session::WorkspaceError;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashSet;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub(crate) const SHUTDOWN_CLEANUP_TIMEOUT_SECS: u64 = 15;

struct UnifiedSession {
    registry: Registry,
    tools_json_cache: [OnceLock<(String, String)>; 3],
    shell: Arc<McpSession>,
    code: Arc<CodeTools>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    workspace: Option<PathBuf>,
    read_only_dirs: Vec<PathBuf>,
    written_policy_hashes: Mutex<HashSet<(PathBuf, String)>>,
    plugin_root: Option<PathBuf>,
    worker_mode: bool,
    ipc_in_flight: OnceLock<Arc<AtomicUsize>>,
    ipc_server_roots_sync: OnceLock<Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>>,
}

impl UnifiedSession {
    #[cfg(test)]
    fn new(
        peer: PeerHandle,
        registry: Registry,
        workspace: Option<PathBuf>,
        worker_mode: bool,
    ) -> Self {
        Self::with_read_only_dirs(peer, registry, workspace, Vec::new(), worker_mode)
    }

    fn with_read_only_dirs(
        peer: PeerHandle,
        registry: Registry,
        workspace: Option<PathBuf>,
        read_only_dirs: Vec<PathBuf>,
        worker_mode: bool,
    ) -> Self {
        let tool_filter = registry.shell_filter();
        let reachable_exits =
            agyrs_shell::shared::tools::ReachableExits::from_tool_filter(&tool_filter);
        let execution_config = build_execution_config(reachable_exits, &read_only_dirs);
        let plugin_root = detect_plugin_root_from_exe();
        let shell = McpSession::with_config(
            peer,
            McpSessionConfig {
                execution_config,
                tool_filter,
                default_workspace: workspace.clone(),
                plugin_root: plugin_root.clone(),
                output_compactor: Some(windows_output_compactor()),
                ..McpSessionConfig::default()
            },
        );
        let allow = registry.can_execute();
        let edits = windows_edit_services(
            Arc::clone(shell.execution()),
            allow,
            registry.find("log_read").is_some(),
        );
        let code_names = registry.code_names();
        let ipc_only_tools = if code_names.is_empty() {
            Vec::new()
        } else {
            agyrs_mcp::tools::register_ipc_only_tools(plugin_root.clone())
        };
        let code = CodeTools::new(
            register_tools_with_services(Some(&code_names), false, plugin_root.clone(), edits),
            allow,
        )
        .with_ipc_only_tools(ipc_only_tools)
        .with_workspace_root_sync(true);
        let roots_rx = shell.workspace().subscribe_roots();
        Self {
            shell,
            code: Arc::new(code),
            roots_rx,
            registry,
            workspace,
            read_only_dirs,
            written_policy_hashes: Mutex::new(HashSet::new()),
            plugin_root,
            worker_mode,
            tools_json_cache: [OnceLock::new(), OnceLock::new(), OnceLock::new()],
            ipc_in_flight: OnceLock::new(),
            ipc_server_roots_sync: OnceLock::new(),
        }
    }

    fn attach_ipc_in_flight(&self, counter: Arc<AtomicUsize>) {
        let _ = self.ipc_in_flight.set(counter);
    }

    fn attach_ipc_server_roots_sync(&self, sync: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>) {
        let _ = self.ipc_server_roots_sync.set(sync);
    }

    fn tools_json_pair(&self) -> &(String, String) {
        let host = self.shell.host_profile();
        let slot = match host.kind {
            HostKind::Generic => 0,
            HostKind::Antigravity => 1,
            HostKind::Codex => 2,
        };
        self.tools_json_cache[slot].get_or_init(|| {
            let defs = self.registry.definitions_reusing_code(&self.code, host);
            let legacy = json!({"tools": defs}).to_string();
            let modern = json!({
                "tools": defs,
                "resultType": "complete",
                "ttlMs": DEFAULT_CACHE_TTL_MS,
                "cacheScope": "public",
            })
            .to_string();
            (legacy, modern)
        })
    }

    async fn workspace_for(&self, ctx: &RequestContext, allow_roots: bool) -> Option<PathBuf> {
        if let Some(path) = &self.workspace {
            return Some(path.clone());
        }
        let resolver = self.shell.workspace();
        let shutdown = ctx.peer.shutdown_token();
        let outcome = match resolver
            .resolve_for_diagnostic_with_roots(
                !ctx.modern_2026 && allow_roots,
                ctx.cancel.clone(),
                shutdown.clone(),
            )
            .await
        {
            Err(WorkspaceError::Timeout) if !ctx.modern_2026 && allow_roots => {
                resolver
                    .resolve_for_diagnostic_no_roots(ctx.cancel.clone(), shutdown)
                    .await
            }
            other => other,
        };
        // An unconfigured process cwd must still pass the code engine's unsafe-fallback and
        // absolute-target inference checks. A verified client root or configured path is trusted.
        let resolved = outcome
            .ok()
            .filter(|root| root.configured || root.fallback_reason.is_none())
            .map(|root| root.path);
        if let Some(ref root) = resolved {
            let mut roots = self.roots_rx.borrow().clone();
            if !roots.contains(root) {
                roots.push(root.clone());
            }
            self.sync_hook_policy_for_roots(&roots);
        }
        resolved
    }

    fn sync_hook_policy_for_roots(&self, roots: &[PathBuf]) {
        sync_hook_policy_for_roots(roots, &self.read_only_dirs, &self.written_policy_hashes);
    }

    fn restore_worker_session_default_root(&self, root: PathBuf) -> bool {
        if !self.worker_mode || self.workspace.is_some() || !root.is_dir() {
            return false;
        }
        if agyrs_core::paths::detect_unsafe_fallback_cwd(&root, self.plugin_root.as_deref())
            .is_some()
        {
            return false;
        }
        self.shell
            .workspace()
            .set_session_default_root(Some(root.clone()));
        self.sync_hook_policy_for_roots(std::slice::from_ref(&root));
        true
    }

    fn restore_worker_ambiguous_session_roots(&self, roots: Vec<PathBuf>) -> bool {
        if !self.worker_mode || self.workspace.is_some() {
            return false;
        }
        self.shell
            .workspace()
            .mark_session_default_root_ambiguous(roots);
        let restored = self.shell.workspace().ambiguous_session_roots();
        if restored.is_empty() {
            return false;
        }
        self.sync_hook_policy_for_roots(&restored);
        true
    }

    fn has_code(&self) -> bool {
        !self.registry.code_names().is_empty()
    }

    fn has_shell(&self) -> bool {
        !self.registry.shell_filter().enabled_tools().is_empty()
    }
}

impl McpHandler for UnifiedSession {
    fn report_cancelled_tool(&self, name: &str) -> bool {
        self.registry
            .find(name)
            .is_some_and(|entry| matches!(entry.engine, Engine::Code(spec) if !spec.read_only))
    }
    fn server_name(&self) -> &'static str {
        "agyrs"
    }
    fn on_client_info(&self, name: &str) {
        self.shell.on_client_info(name);
    }
    fn on_initialize(&self, roots: bool, changed: bool) {
        self.shell
            .on_initialize(roots && self.workspace.is_none(), changed);
    }
    fn on_roots_list_changed(&self) {
        self.shell.on_roots_list_changed();
    }
    fn on_protocol_era(&self, modern: bool) {
        self.shell.on_protocol_era(modern);
    }
    fn is_modern_2026(&self) -> bool {
        self.shell.is_modern_2026()
    }

    fn list_tools(&self) -> Vec<Value> {
        self.registry
            .definitions_reusing_code(&self.code, self.shell.host_profile())
    }
    fn list_tools_raw_json(&self) -> Option<&str> {
        Some(&self.tools_json_pair().0)
    }
    fn list_tools_raw_json_2026(&self) -> Option<&str> {
        Some(&self.tools_json_pair().1)
    }
    fn instructions(&self) -> Option<Cow<'_, str>> {
        if !self.has_code() {
            return Some(crate::guides::shell_instructions_for(
                &self.registry.shell_filter(),
            ));
        }
        let prompt_hint = {
            let names = crate::guides::enabled_prompt_names(&self.registry);
            if names.is_empty() {
                String::new()
            } else {
                format!(" Guides (MCP prompts): {}.", names.join(", "))
            }
        };
        let code_tools: Vec<&str> = self
            .registry
            .tool_names()
            .into_iter()
            .filter(|name| !Registry::is_shell_name(name))
            .collect();
        let code_prefix = if self.registry.can_edit() {
            format!(
                "Inspect and edit workspace source (tools: {}).",
                code_tools.join(", ")
            )
        } else {
            format!(
                "Inspect workspace source (read-only; tools: {}).",
                code_tools.join(", ")
            )
        };
        if !self.has_shell() {
            return Some(Cow::Owned(format!("{code_prefix}{prompt_hint}")));
        }
        let shell_hint = crate::guides::shell_instructions_for(&self.registry.shell_filter());
        Some(Cow::Owned(format!(
            "{code_prefix} {shell_hint}{prompt_hint}"
        )))
    }

    fn initialize_capabilities(&self) -> Value {
        let has_guides = !crate::guides::enabled_prompt_names(&self.registry).is_empty();
        let shell_caps = self
            .has_shell()
            .then(|| self.shell.initialize_capabilities());
        build_unified_capabilities(has_guides, self.worker_mode, shell_caps)
    }

    fn drain_status(&self) -> Option<Value> {
        if !self.worker_mode {
            return None;
        }
        let shell_fg = self.shell.execution().in_flight_count();
        let verify_in_flight = self.shell.execution().verify_in_flight_count();
        let verify_pending = self.shell.execution().verify_untracked_in_flight_count();
        let ipc_in_flight = self
            .ipc_in_flight
            .get()
            .map_or(0, |counter| counter.load(Ordering::Acquire));
        let workspace_roots = dedup_root_strings(self.roots_rx.borrow().iter());
        let active_rx = self.code.subscribe_active_roots();
        let active_snapshot = active_rx.borrow().clone();
        let tracked_roots = self.code.tracked_workspace_roots();
        let active_roots = dedup_root_strings(active_snapshot.iter().chain(tracked_roots.iter()));
        let workspace = self.shell.workspace();
        let session_default_root = workspace
            .session_default_root()
            .map(|p| p.to_string_lossy().into_owned());
        let ambiguous_roots = workspace.ambiguous_session_roots();
        let ambiguous_session_roots = dedup_root_strings(ambiguous_roots.iter());
        Some(json!({
            "active_jobs": self.shell.execution().jobs().active_total(),
            "running_foreground": shell_fg + verify_pending + ipc_in_flight,
            "running_ipc": ipc_in_flight,
            "running_inline_verify": verify_in_flight,
            "has_checkpoints": agyrs_edits::has_ephemeral_checkpoints(),
            "workspace_roots": workspace_roots,
            "active_roots": active_roots,
            "session_default_root": session_default_root,
            "ambiguous_session_roots": ambiguous_session_roots,
            "pid": std::process::id(),
            "build_git_sha": agyrs_mcp::build_git_sha(),
        }))
    }

    fn restore_worker_roots(
        &self,
        workspace_roots: Vec<PathBuf>,
        active_roots: Vec<PathBuf>,
    ) -> bool {
        if !self.worker_mode {
            return false;
        }
        if self.workspace.is_none() && !workspace_roots.is_empty() {
            self.sync_hook_policy_for_roots(&workspace_roots);
            self.shell.workspace().seed_published_roots(workspace_roots);
            let published = self.roots_rx.borrow().clone();
            if let Some(sync) = self.ipc_server_roots_sync.get() {
                sync(published);
            }
        }
        if !active_roots.is_empty() {
            self.code.seed_active_roots(&active_roots);
        }
        true
    }

    fn list_prompts(&self) -> Value {
        crate::guides::list_prompts(&self.registry)
    }
    fn get_prompt(&self, name: &str) -> Result<Value, RpcError> {
        crate::guides::get_prompt(&self.registry, name)
    }

    fn list_resources(&self) -> Value {
        crate::guides::list_resources(&self.registry)
    }
    fn list_resource_templates(&self) -> Value {
        json!({ "resourceTemplates": [] })
    }
    fn read_resource(&self, uri: &str) -> Result<Value, RpcError> {
        crate::guides::read_resource(&self.registry, uri)
    }

    fn prepare_arguments(&self, name: &str, args: Value) -> Result<Value, RpcError> {
        let Some(entry) = self.registry.find(name) else {
            // Defer disabled/retired/unknown tool errors to `call_tool` so all surfaces return a
            // consistent MCP `isError: true` payload (after verifying params.arguments shape).
            return self.shell.prepare_arguments(name, args);
        };
        match entry.engine {
            Engine::Code(_) => parse_tool_arguments_owned(entry.name, args)
                .map(Value::Object)
                .map_err(RpcError::invalid_params),
            Engine::Shell => self.shell.prepare_arguments(entry.name, args),
        }
    }
    fn call_tool(
        &self,
        name: String,
        args: Value,
        ctx: RequestContext,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + '_>> {
        Box::pin(async move {
            let Some(entry) = self.registry.find(&name) else {
                if Registry::is_shell_name(&name) {
                    // The shell session supplies the disabled-tool error for known shell tools.
                    return self.shell.call_tool(name, args, ctx).await;
                }
                let msg = format_unknown_tool_error(&name);
                return json!({"isError": true, "content":[{"type":"text", "text": msg}]});
            };
            match entry.engine {
                Engine::Shell => {
                    let result = self.shell.call_tool(entry.name.to_owned(), args, ctx).await;
                    let roots = self.roots_rx.borrow().clone();
                    self.sync_hook_policy_for_roots(&roots);
                    result
                }
                Engine::Code(_) => {
                    let host = self.shell.host_profile();
                    let Value::Object(args) = args else {
                        return json!({"isError":true,"content":[{"type":"text","text":"Expected object arguments."}]});
                    };
                    let needs_sibling_roots =
                        agyrs_mcp::protocol::tool_needs_workspace_roots(entry.name, &args);
                    let mut root = self
                        .workspace_for(
                            &ctx,
                            should_request_roots_for_args(&args) || needs_sibling_roots,
                        )
                        .await;
                    if self.workspace.is_none()
                        && root.is_none()
                        && self.roots_rx.borrow().is_empty()
                    {
                        let ambiguous = self.shell.workspace().ambiguous_session_roots();
                        match resolve_ambiguous_roots_guard(
                            entry.name,
                            &args,
                            &ambiguous,
                            self.plugin_root.as_deref(),
                        ) {
                            Ok(Some(inferred_root)) => root = Some(inferred_root),
                            Ok(None) => {}
                            Err(msg) => {
                                let output = agyrs_mcp::tools::rejected_before_dispatch(
                                    entry.name, &args, msg,
                                );
                                return tool_result_for_host(output, host);
                            }
                        }
                    }
                    let client_workspace_roots = if needs_sibling_roots {
                        self.roots_rx.borrow().clone()
                    } else {
                        Vec::new()
                    };
                    let call = ToolCallOverrides {
                        inline_max_bytes: Some(host.inline_max_bytes),
                        entered_at: Some(ctx.entered_at),
                        client_workspace_roots,
                        cancel: Some(ctx.cancel),
                        ..Default::default()
                    };
                    let mut output = self
                        .code
                        .call(entry.name, args, root, call)
                        .await
                        .expect("registry and code dispatch share the same tool selection");
                    if self.registry.find("read_slices").is_none() {
                        agyrs_core::spill::use_host_reader(&mut output, host.kind);
                    }
                    tool_result_for_host(output, host)
                }
            }
        })
    }
}

pub async fn serve(
    registry: Registry,
    workspace: Option<PathBuf>,
    read_only_dirs: Vec<PathBuf>,
    ipc: bool,
    worker_mode: bool,
) -> io::Result<()> {
    // A roots/list workspace is not known yet. Its first checkpoint open
    // performs the same periodic sweep after resolving the workspace boundary.
    let checkpoint_sweep = workspace
        .clone()
        .map(|root| tokio::task::spawn_blocking(move || agyrs_edits::sweep_orphan_tx_dirs(&root)));
    drop(tokio::task::spawn_blocking(
        agyrs_core::spill::sweep_stale_spill_dirs,
    ));
    let (_watch, host_exit) = observe_host_exit(!worker_mode);
    let result = serve_io_with_read_only(
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        registry,
        ServeIoConfig {
            workspace,
            read_only_dirs,
            ipc_options: ipc.then(IpcServerOptions::default),
            worker_mode,
        },
        host_exit,
    )
    .await;
    if let Some(handle) = checkpoint_sweep {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
    }
    result
}

struct ServeIoConfig {
    workspace: Option<PathBuf>,
    read_only_dirs: Vec<PathBuf>,
    ipc_options: Option<IpcServerOptions>,
    worker_mode: bool,
}

#[cfg(test)]
async fn serve_io<R, W>(
    reader: R,
    writer: W,
    registry: Registry,
    workspace: Option<PathBuf>,
    ipc_options: Option<IpcServerOptions>,
    worker_mode: bool,
    host_exit: CancellationToken,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_io_with_read_only(
        reader,
        writer,
        registry,
        ServeIoConfig {
            workspace,
            read_only_dirs: Vec::new(),
            ipc_options,
            worker_mode,
        },
        host_exit,
    )
    .await
}

async fn serve_io_with_read_only<R, W>(
    reader: R,
    writer: W,
    registry: Registry,
    cfg: ServeIoConfig,
    host_exit: CancellationToken,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let ServeIoConfig {
        workspace,
        read_only_dirs,
        ipc_options,
        worker_mode,
    } = cfg;
    let (peer, driver) = create_peer();
    let session = Arc::new(UnifiedSession::with_read_only_dirs(
        peer.clone(),
        registry,
        workspace,
        read_only_dirs,
        worker_mode,
    ));
    if let Some(ref ws) = session.workspace {
        session.sync_hook_policy_for_roots(std::slice::from_ref(ws));
    } else {
        let initial_roots = session.roots_rx.borrow().clone();
        session.sync_hook_policy_for_roots(&initial_roots);
    }
    let listener = if session.has_code()
        && let Some(mut options) = ipc_options
    {
        if options.plugin_root.is_none() {
            options.plugin_root = session.plugin_root.clone();
        }
        if options.process_creation_100ns.is_none() {
            options.process_creation_100ns =
                agyrs_win32::win32::process_creation_time_100ns(std::process::id());
        }
        if options.on_session_registered.is_none() {
            let session_ref = Arc::clone(&session);
            options.on_session_registered = Some(Arc::new(move |roots, _conv_id| {
                let has_verified_client_roots = !session_ref.roots_rx.borrow().is_empty();
                if session_ref.workspace.is_none() && !has_verified_client_roots {
                    session_ref.shell.workspace().register_session_roots(roots);
                }
                session_ref.sync_hook_policy_for_roots(roots);
            }));
        }
        match start_ipc_server_for_tools(
            Arc::clone(&session.code),
            session.shell.workspace().subscribe_roots(),
            options,
        )
        .await
        {
            Ok(handle) => {
                session.attach_ipc_in_flight(handle.in_flight_counter());
                session.attach_ipc_server_roots_sync(handle.server_roots_sync_hook());
                Some(handle)
            }
            Err(err) => {
                eprintln!("Warning: failed to start agyrs session IPC listener: {err}");
                None
            }
        }
    } else {
        None
    };
    let shell_shutdown = if worker_mode {
        CancellationToken::new()
    } else {
        peer.shutdown_token()
    };
    let output_shutdown = host_exit.clone();
    let signal = peer.clone();
    let signal_shell_shutdown = shell_shutdown.clone();
    let signal_task = tokio::spawn(async move {
        tokio::select! {
            () = host_exit.cancelled() => {}
            Ok(()) = tokio::signal::ctrl_c() => {}
        }
        signal.shutdown();
        signal_shell_shutdown.cancel();
    });
    // Close running process trees as soon as the wire closes (or after IPC drain completes in
    // worker mode), while existing code calls unwind their verify/rollback transactions.
    // Draining an unrelated search cannot delay cleanup.
    let shell = Arc::clone(&session.shell);
    let cleanup_shutdown = shell_shutdown.clone();
    let cleanup = tokio::spawn(async move {
        cleanup_shutdown.cancelled().await;
        shell.close().await;
    });
    let restore_default = Arc::clone(&session);
    let restore_ambiguous = Arc::clone(&session);
    let wrapped_reader = WorkerRestoreReader::new(
        reader,
        worker_mode,
        move |root| {
            restore_default.restore_worker_session_default_root(root);
        },
        move |roots| {
            restore_ambiguous.restore_worker_ambiguous_session_roots(roots);
        },
    );
    let result = driver
        .run_with_output_shutdown(wrapped_reader, writer, session, output_shutdown)
        .await;
    if worker_mode {
        // Under supervisor hot-reload, stop IPC discovery/accepts first and let any IPC calls
        // that slipped in during `Swapping` finish before cancelling shell verify processes.
        if let Some(handle) = listener {
            handle.drain_then_shutdown().await;
        }
        shell_shutdown.cancel();
        peer.shutdown();
    } else {
        peer.shutdown();
        if let Some(handle) = listener {
            handle.shutdown().await;
        }
    }
    if tokio::time::timeout(Duration::from_secs(SHUTDOWN_CLEANUP_TIMEOUT_SECS), cleanup)
        .await
        .is_err()
    {
        eprintln!(
            "Warning: timed out waiting for agyrs session cleanup after {SHUTDOWN_CLEANUP_TIMEOUT_SECS}s."
        );
    }
    agyrs_edits::close_checkpoint_session();
    agyrs_lsp::LspManager::global().shutdown_all().await;
    signal_task.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Profile;
    use agyrs_shell::mcp::JSONRPC_RESOURCE_NOT_FOUND;
    use std::time::Instant;

    #[tokio::test]
    async fn host_exit_stops_standalone_or_worker_with_open_stdio() {
        for worker in [false, true] {
            let (mut host, server) = tokio::io::duplex(32);
            let (reader, writer) = tokio::io::split(server);
            let registry =
                Registry::select(Profile::All, None, None, false).expect("valid profile");
            let exit = CancellationToken::new();
            let task = tokio::spawn(serve_io(
                BufReader::new(reader),
                writer,
                registry,
                None,
                None,
                worker,
                exit.clone(),
            ));
            tokio::io::AsyncWriteExt::write_all(&mut host, b"Content-Length: x\r\n\r\n")
                .await
                .expect("send invalid frame");
            let mut first = [0u8; 1];
            tokio::time::timeout(
                Duration::from_secs(3),
                tokio::io::AsyncReadExt::read_exact(&mut host, &mut first),
            )
            .await
            .expect("reply started")
            .expect("first reply byte");
            exit.cancel();
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .expect("session stopped")
                .expect("join")
                .expect("shutdown");
        }
    }
    fn test_session_with_options(
        profile: Profile,
        read_only: bool,
        worker_mode: bool,
    ) -> (UnifiedSession, RequestContext) {
        let (peer, _driver) = create_peer();
        let registry = Registry::select(profile, None, None, read_only).expect("valid profile");
        let session = UnifiedSession::new(
            peer.clone(),
            registry,
            Some(std::env::temp_dir()),
            worker_mode,
        );
        let ctx = RequestContext {
            cancel: CancellationToken::new(),
            progress_token: None,
            peer,
            modern_2026: true,
            entered_at: Instant::now(),
        };
        (session, ctx)
    }

    fn test_session_with_worker(
        profile: Profile,
        worker_mode: bool,
    ) -> (UnifiedSession, RequestContext) {
        test_session_with_options(profile, false, worker_mode)
    }

    fn test_session(profile: Profile) -> (UnifiedSession, RequestContext) {
        test_session_with_options(profile, false, false)
    }

    fn resource_uris(val: &Value) -> Vec<&str> {
        val["resources"]
            .as_array()
            .expect("resources array")
            .iter()
            .filter_map(|item| item["uri"].as_str())
            .collect()
    }

    fn prompt_names(val: &Value) -> Vec<&str> {
        val["prompts"]
            .as_array()
            .expect("prompts array")
            .iter()
            .filter_map(|item| item["name"].as_str())
            .collect()
    }

    fn template_uris(val: &Value) -> Vec<&str> {
        val["resourceTemplates"]
            .as_array()
            .expect("resourceTemplates array")
            .iter()
            .filter_map(|item| item["uriTemplate"].as_str())
            .collect()
    }

    #[tokio::test]
    async fn unified_session_scopes_prompts_and_resources_by_profile() {
        // 1. Profile::All exposes both consolidated skill guides, resources, and capabilities.
        let (all, all_ctx) = test_session(Profile::All);
        assert_eq!(
            prompt_names(&all.list_prompts()),
            vec!["agyrs-code-intel-guide", "agyrs-edit-shell-guide"]
        );
        for pname in ["agyrs-code-intel-guide", "agyrs-edit-shell-guide"] {
            assert!(all.get_prompt(pname).is_ok(), "missing prompt {pname}");
        }
        let all_caps = all.initialize_capabilities();
        assert!(all_caps.get("prompts").is_some());
        assert!(all_caps.get("resources").is_some());
        let all_res = all.list_resources();
        let all_uris = resource_uris(&all_res);
        assert_eq!(
            all_uris,
            vec![
                "skill://agyrs-code-intel/SKILL.md",
                "skill://agyrs-edit-shell/SKILL.md",
            ]
        );
        assert!(template_uris(&all.list_resource_templates()).is_empty());
        let all_log_err = all
            .read_resource_async("agyrs-shell://logs/log-1", all_ctx.clone())
            .await
            .expect_err("removed agyrs-shell://logs resource must return not found");
        assert_eq!(all_log_err.code, JSONRPC_RESOURCE_NOT_FOUND);
        for uri in &all_uris {
            let read = all
                .read_resource_async(uri, all_ctx.clone())
                .await
                .unwrap_or_else(|e| panic!("failed to read {uri}: {e:?}"));
            assert!(
                read["contents"][0]["text"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            );
        }
        let unknown_err = all
            .read_resource_async("skill://unknown/SKILL.md", all_ctx)
            .await
            .expect_err("unknown skill URI must fail");
        assert_eq!(unknown_err.code, JSONRPC_RESOURCE_NOT_FOUND);
        all.shell.close().await;

        // 2. Profile::Code exposes code-intel + edit-shell guides (apply_edits/checkpoint enabled).
        let (code, code_ctx) = test_session(Profile::Code);
        assert_eq!(
            prompt_names(&code.list_prompts()),
            vec!["agyrs-code-intel-guide", "agyrs-edit-shell-guide"]
        );
        let code_caps = code.initialize_capabilities();
        assert!(code_caps.get("prompts").is_some());
        assert!(code_caps.get("resources").is_some());
        assert!(code.get_prompt("agyrs-code-intel-guide").is_ok());
        assert!(code.get_prompt("agyrs-edit-shell-guide").is_ok());
        assert!(code.get_prompt("agyrs-recon-guide").is_err());
        let code_res = code.list_resources();
        let code_uris = resource_uris(&code_res);
        assert_eq!(
            code_uris,
            vec![
                "skill://agyrs-code-intel/SKILL.md",
                "skill://agyrs-edit-shell/SKILL.md",
            ]
        );
        assert!(template_uris(&code.list_resource_templates()).is_empty());
        let old_shell_skill_err = code
            .read_resource_async("skill://agyrs-shell/SKILL.md", code_ctx.clone())
            .await
            .expect_err("legacy skill://agyrs-shell URI must return not found");
        assert_eq!(old_shell_skill_err.code, JSONRPC_RESOURCE_NOT_FOUND);
        let shell_log_err = code
            .read_resource_async("agyrs-shell://logs/log-1", code_ctx.clone())
            .await
            .expect_err("Profile::Code must reject shell log resource");
        assert_eq!(shell_log_err.code, JSONRPC_RESOURCE_NOT_FOUND);
        assert!(
            code.read_resource_async("skill://agyrs-code-intel/SKILL.md", code_ctx)
                .await
                .is_ok()
        );
        code.shell.close().await;

        // 3. Profile::Shell exposes only agyrs-edit-shell-guide + skill://agyrs-edit-shell/SKILL.md.
        let (shell, shell_ctx) = test_session(Profile::Shell);
        let shell_instr = shell.instructions().expect("shell instructions");
        assert!(
            shell_instr.contains("Omit cwd when a single workspace is active"),
            "{shell_instr}"
        );
        assert!(
            !shell_instr.contains("Pass cwd for project commands."),
            "{shell_instr}"
        );
        assert_eq!(
            prompt_names(&shell.list_prompts()),
            vec!["agyrs-edit-shell-guide"]
        );
        assert!(shell.get_prompt("agyrs-edit-shell-guide").is_ok());
        assert!(shell.get_prompt("agyrs-code-intel-guide").is_err());
        let shell_res = shell.list_resources();
        let shell_uris = resource_uris(&shell_res);
        assert_eq!(shell_uris, vec!["skill://agyrs-edit-shell/SKILL.md"]);
        assert!(template_uris(&shell.list_resource_templates()).is_empty());
        let shell_log_err = shell
            .read_resource_async("agyrs-shell://logs/log-1", shell_ctx.clone())
            .await
            .expect_err("Profile::Shell must reject removed shell log resource");
        assert_eq!(shell_log_err.code, JSONRPC_RESOURCE_NOT_FOUND);
        let snap_err = shell
            .read_resource_async("agyrs://snapshot", shell_ctx.clone())
            .await
            .expect_err("Profile::Shell must reject snapshot resource");
        assert_eq!(snap_err.code, JSONRPC_RESOURCE_NOT_FOUND);
        let code_skill_err = shell
            .read_resource_async("skill://agyrs-code-intel/SKILL.md", shell_ctx.clone())
            .await
            .expect_err("Profile::Shell must reject code-intel skill resource");
        assert_eq!(code_skill_err.code, JSONRPC_RESOURCE_NOT_FOUND);
        assert!(
            shell
                .read_resource_async("skill://agyrs-edit-shell/SKILL.md", shell_ctx)
                .await
                .is_ok()
        );
        shell.shell.close().await;

        // 4. Profile::All --read-only keeps code-intel + read-only edit-shell guide; omits write/bash prose.
        let (all_ro, all_ro_ctx) = test_session_with_options(Profile::All, true, false);
        assert_eq!(
            prompt_names(&all_ro.list_prompts()),
            vec!["agyrs-code-intel-guide", "agyrs-edit-shell-guide"]
        );
        let ro_instr = all_ro.instructions().expect("all ro instructions");
        assert!(
            ro_instr.starts_with("Inspect workspace source (read-only;"),
            "{ro_instr}"
        );
        assert!(!ro_instr.contains("apply_edits"), "{ro_instr}");
        assert!(!ro_instr.contains("bash, pwsh"), "{ro_instr}");
        let ro_shell_guide = all_ro
            .get_prompt("agyrs-edit-shell-guide")
            .expect("read-only edit-shell guide");
        let ro_shell_body = ro_shell_guide["messages"][0]["content"]["text"]
            .as_str()
            .expect("guide body");
        assert!(!ro_shell_body.contains("exec_batch"), "{ro_shell_body}");
        assert!(!ro_shell_body.contains("job_start"), "{ro_shell_body}");
        assert!(ro_shell_body.contains("log_read"), "{ro_shell_body}");
        assert!(ro_shell_body.contains("utf-16le"), "{ro_shell_body}");
        assert!(!ro_shell_body.contains("utf-16be"), "{ro_shell_body}");
        assert!(!ro_shell_body.contains("gbk"), "{ro_shell_body}");
        let ro_resources = all_ro.list_resources();
        let ro_shell_meta = ro_resources["resources"]
            .as_array()
            .expect("ro resources array")
            .iter()
            .find(|r| r["uri"] == "skill://agyrs-edit-shell/SKILL.md")
            .expect("edit-shell resource in all --read-only");
        let expected_ro_guide =
            agyrs_shell::shared::tools::inspection_guide_body(&all_ro.registry.shell_filter());
        assert_eq!(ro_shell_meta["size"], json!(expected_ro_guide.len()));
        let ro_shell_res = all_ro
            .read_resource_async("skill://agyrs-edit-shell/SKILL.md", all_ro_ctx.clone())
            .await
            .expect("read-only edit-shell resource");
        assert_eq!(
            ro_shell_res["contents"][0]["text"],
            json!(expected_ro_guide)
        );
        assert!(
            all_ro
                .read_resource_async("skill://agyrs-recon/SKILL.md", all_ro_ctx)
                .await
                .is_err()
        );
        all_ro.shell.close().await;

        // 5. Profile::Code --read-only keeps code-intel guide only and omits edit-shell guide & edit prose.
        let (code_ro, code_ro_ctx) = test_session_with_options(Profile::Code, true, false);
        assert_eq!(
            prompt_names(&code_ro.list_prompts()),
            vec!["agyrs-code-intel-guide"]
        );
        assert!(code_ro.get_prompt("agyrs-edit-shell-guide").is_err());
        assert!(
            code_ro
                .read_resource_async("skill://agyrs-edit-shell/SKILL.md", code_ro_ctx)
                .await
                .is_err()
        );
        let code_ro_instr = code_ro.instructions().expect("code ro instructions");
        assert!(
            !code_ro_instr.to_ascii_lowercase().contains("edit"),
            "{code_ro_instr}"
        );
        code_ro.shell.close().await;
    }

    #[tokio::test]
    async fn rename_symbol_only_session_omits_read_only_and_exposes_edit_shell_guide() {
        let (peer, _driver) = create_peer();
        let registry = Registry::select(Profile::All, Some("rename_symbol"), None, false)
            .expect("rename_symbol selection");
        let session =
            UnifiedSession::new(peer.clone(), registry, Some(std::env::temp_dir()), false);
        let ctx = RequestContext {
            cancel: CancellationToken::new(),
            progress_token: None,
            peer,
            modern_2026: true,
            entered_at: Instant::now(),
        };
        let instr = session.instructions().expect("rename_symbol instructions");
        assert!(
            !instr.to_ascii_lowercase().contains("read-only"),
            "rename_symbol session must not advertise read-only: {instr}"
        );
        assert!(
            instr.contains("rename_symbol") && instr.contains("agyrs-edit-shell-guide"),
            "instructions should list rename_symbol and edit-shell guide: {instr}"
        );
        assert_eq!(
            prompt_names(&session.list_prompts()),
            vec!["agyrs-code-intel-guide", "agyrs-edit-shell-guide"]
        );
        assert!(session.get_prompt("agyrs-edit-shell-guide").is_ok());
        assert!(
            session
                .read_resource_async("skill://agyrs-edit-shell/SKILL.md", ctx)
                .await
                .is_ok()
        );
        session.shell.close().await;
    }

    #[tokio::test]
    async fn unified_session_caches_both_legacy_and_modern_2026_tools_list() {
        let (session, _ctx) = test_session(Profile::All);
        let legacy_raw = session
            .list_tools_raw_json()
            .expect("legacy cached tools json");
        let modern_raw = session
            .list_tools_raw_json_2026()
            .expect("modern 2026 cached tools json");
        let legacy: Value = serde_json::from_str(legacy_raw).expect("valid legacy json");
        let modern: Value = serde_json::from_str(modern_raw).expect("valid modern json");
        assert_eq!(legacy["tools"], modern["tools"]);
        assert_eq!(modern["resultType"], "complete");
        assert_eq!(modern["ttlMs"], DEFAULT_CACHE_TTL_MS);
        assert_eq!(modern["cacheScope"], "public");
        assert_eq!(
            legacy["tools"].as_array().map(Vec::len),
            Some(session.registry.tool_names().len())
        );
        session.shell.close().await;
    }

    #[tokio::test]
    async fn modern_2026_delayed_client_info_refreshes_host_profile_and_tools_json_cache() {
        use agyrs_core::limits::{
            ANTIGRAVITY_INLINE_MAX_BYTES, CODEX_INLINE_MAX_BYTES, HostProfile,
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let env_profile_set = std::env::var("AGYRS_HOST_PROFILE").ok().is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "codex" | "antigravity" | "generic"
            )
        });
        let env_limit_set = std::env::var("AGYRS_MAX_INLINE_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .is_some();

        // 1. Direct session API: querying host_profile/tools_json_pair before clientInfo must not lock Generic.
        let (session, _ctx) = test_session(Profile::All);
        let initial_host = session.shell.host_profile();
        let initial_modern: Value = serde_json::from_str(
            session
                .list_tools_raw_json_2026()
                .expect("initial 2026 tools json"),
        )
        .expect("valid initial 2026 json");
        if !env_profile_set {
            assert_eq!(initial_host.kind, HostKind::Generic);
        }

        // Blank/whitespace clientInfo must remain unlocked.
        session.on_client_info("");
        session.on_client_info("   ");
        if !env_profile_set {
            assert_eq!(session.shell.host_profile().kind, HostKind::Generic);
        }

        // Delayed clientInfo="codex" must lock Codex and refresh cached tools JSON (budget, eager, _meta).
        session.on_client_info("codex");
        let expected_codex = HostProfile::resolve("codex");
        assert_eq!(session.shell.host_profile().kind, expected_codex.kind);
        assert_eq!(
            session.shell.host_profile().inline_max_bytes,
            expected_codex.inline_max_bytes
        );
        let codex_modern: Value = serde_json::from_str(
            session
                .list_tools_raw_json_2026()
                .expect("refreshed codex 2026 tools json"),
        )
        .expect("valid codex 2026 json");
        let codex_legacy: Value = serde_json::from_str(
            session
                .list_tools_raw_json()
                .expect("refreshed codex legacy tools json"),
        )
        .expect("valid codex legacy json");
        assert_eq!(codex_modern["tools"], codex_legacy["tools"]);

        if !env_profile_set {
            assert_ne!(initial_modern["tools"], codex_modern["tools"]);
            let tools = codex_modern["tools"].as_array().expect("tools array");
            let mut eager: Vec<&str> = tools
                .iter()
                .filter(|t| t["_meta"]["anthropic/alwaysLoad"] == json!(true))
                .filter_map(|t| t["name"].as_str())
                .collect();
            eager.sort_unstable();
            assert_eq!(eager, vec!["batch_search", "exec", "read_slices"]);
            if !env_limit_set {
                assert_eq!(
                    session.shell.host_profile().inline_max_bytes,
                    CODEX_INLINE_MAX_BYTES
                );
                assert!(
                    tools.iter().all(|t| {
                        t["_meta"]["anthropic/maxResultSizeChars"] == json!(CODEX_INLINE_MAX_BYTES)
                    }),
                    "expected Codex maxResultSizeChars on every tool"
                );
            }
            // Once locked by the first non-empty clientInfo, subsequent clientInfo must not override it.
            session.on_client_info("antigravity");
            assert_eq!(session.shell.host_profile().kind, HostKind::Codex);
        }
        session.shell.close().await;

        // 2. Delayed Antigravity clientInfo on a fresh session refreshes to Antigravity budget.
        let (agy_session, _ctx2) = test_session(Profile::All);
        let _ = agy_session.list_tools_raw_json_2026();
        agy_session.on_client_info("Antigravity CLI");
        if !env_profile_set {
            assert_eq!(agy_session.shell.host_profile().kind, HostKind::Antigravity);
            if !env_limit_set {
                let agy_modern: Value = serde_json::from_str(
                    agy_session
                        .list_tools_raw_json_2026()
                        .expect("antigravity 2026 tools json"),
                )
                .expect("valid antigravity json");
                let tools = agy_modern["tools"].as_array().expect("tools array");
                assert!(tools.iter().all(|t| {
                    t["_meta"]["anthropic/maxResultSizeChars"]
                        == json!(ANTIGRAVITY_INLINE_MAX_BYTES)
                }));
            }
        }
        agy_session.shell.close().await;

        // 3. Wire-level Modern2026: server/discover + tools/list without clientInfo, then tools/list with codex clientInfo.
        if !env_profile_set && !env_limit_set {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (server_read, server_write) = tokio::io::split(server_io);
            let (client_read, mut client_write) = tokio::io::split(client_io);
            let mut client_reader = BufReader::new(client_read);
            let registry =
                Registry::select(Profile::All, None, None, false).expect("valid profile");
            let exit = CancellationToken::new();
            let serve_task = tokio::spawn(serve_io(
                BufReader::new(server_read),
                server_write,
                registry,
                Some(std::env::temp_dir()),
                None,
                false,
                exit.clone(),
            ));

            let reqs = [
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "server/discover",
                    "params": {
                        "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/list",
                    "params": {
                        "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/list",
                    "params": {
                        "_meta": {
                            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                            "io.modelcontextprotocol/clientInfo": { "name": "codex", "version": "1.0" }
                        }
                    }
                }),
            ];
            for req in reqs {
                client_write
                    .write_all(format!("{req}\n").as_bytes())
                    .await
                    .expect("write rpc");
            }
            client_write.flush().await.expect("flush");

            let mut replies = Vec::new();
            let mut line = String::new();
            for _ in 0..3 {
                line.clear();
                let n = tokio::time::timeout(
                    Duration::from_secs(5),
                    client_reader.read_line(&mut line),
                )
                .await
                .expect("reply timeout")
                .expect("read line");
                assert!(n > 0, "unexpected EOF");
                replies.push(serde_json::from_str::<Value>(line.trim()).expect("valid json"));
            }

            let list_before = replies
                .iter()
                .find(|m| m["id"] == 2)
                .expect("first tools/list reply");
            let list_after = replies
                .iter()
                .find(|m| m["id"] == 3)
                .expect("second tools/list reply");
            let before_tools = list_before["result"]["tools"]
                .as_array()
                .expect("before tools");
            let after_tools = list_after["result"]["tools"]
                .as_array()
                .expect("after tools");
            assert!(
                before_tools
                    .iter()
                    .all(|t| t["_meta"].get("anthropic/maxResultSizeChars").is_none()),
                "initial Generic tools/list must omit maxResultSizeChars"
            );
            assert!(
                after_tools.iter().all(|t| {
                    t["_meta"]["anthropic/maxResultSizeChars"] == json!(CODEX_INLINE_MAX_BYTES)
                }),
                "delayed Codex clientInfo must refresh tools/list maxResultSizeChars"
            );

            drop(client_write);
            drop(client_reader);
            exit.cancel();
            let res = tokio::time::timeout(Duration::from_secs(5), serve_task)
                .await
                .expect("serve_io finish")
                .expect("join");
            assert!(res.is_ok(), "serve_io failed: {res:?}");
        }
    }

    #[tokio::test]
    async fn worker_mode_enables_list_changed_and_drain_status() {
        let (plain, _ctx) = test_session_with_worker(Profile::All, false);
        assert_eq!(
            plain.initialize_capabilities()["tools"]["listChanged"],
            false
        );
        assert!(plain.drain_status().is_none());
        plain.shell.close().await;

        let (worker, _ctx) = test_session_with_worker(Profile::All, true);
        assert_eq!(
            worker.initialize_capabilities()["tools"]["listChanged"],
            true
        );
        let status = worker.drain_status().expect("worker drain status");
        assert_eq!(status["active_jobs"], 0);
        assert_eq!(status["running_foreground"], 0);
        assert_eq!(status["running_ipc"], 0);
        assert_eq!(status["running_inline_verify"], 0);
        assert_eq!(status["pid"], std::process::id());
        assert!(
            status["build_git_sha"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        worker.shell.close().await;
    }

    #[tokio::test]
    async fn drain_status_counts_active_ipc_and_inline_verify_calls() {
        use agyrs_shell::session::InlineVerifyRequest;

        let (worker, _ctx) = test_session_with_worker(Profile::All, true);
        let ipc_counter = Arc::new(AtomicUsize::new(0));
        worker.attach_ipc_in_flight(Arc::clone(&ipc_counter));

        let idle = worker.drain_status().expect("worker drain status");
        assert_eq!(idle["running_foreground"], 0);
        assert_eq!(idle["running_ipc"], 0);
        assert_eq!(idle["running_inline_verify"], 0);

        // 1. Active IPC call increments both running_ipc and running_foreground.
        ipc_counter.fetch_add(1, Ordering::AcqRel);
        let during_ipc = worker.drain_status().expect("drain status during ipc");
        assert_eq!(during_ipc["running_ipc"], 1);
        assert_eq!(during_ipc["running_inline_verify"], 0);
        assert_eq!(during_ipc["running_foreground"], 1);

        // 2. Concurrent inline apply_edits --verify increments running_inline_verify and running_foreground.
        let cancel = CancellationToken::new();
        let exec = Arc::clone(worker.shell.execution());
        let verify_cancel = cancel.clone();
        let verify_task = tokio::spawn(async move {
            exec.execute_inline_verify(
                InlineVerifyRequest {
                    runtime: None,
                    foreground_wait_ms: None,
                    command: "sleep 10".to_string(),
                    cwd: std::env::temp_dir(),
                    deadline: Instant::now() + Duration::from_secs(15),
                    capture_bytes: 4096,
                    retain_log: false,
                },
                verify_cancel,
            )
            .await
        });

        let verify_observed = tokio::time::timeout(Duration::from_secs(5), async {
            while worker.shell.execution().verify_in_flight_count() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            verify_observed.is_ok(),
            "inline verify call should increment verify_in_flight_count()"
        );

        let during_both = worker
            .drain_status()
            .expect("drain status during ipc + inline verify");
        assert_eq!(during_both["running_ipc"], 1);
        assert_eq!(during_both["running_inline_verify"], 1);
        assert_eq!(during_both["running_foreground"], 2);

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), verify_task)
            .await
            .expect("cancelled inline verify exits promptly")
            .expect("verify task join");

        let after_verify = worker.drain_status().expect("drain status after verify");
        assert_eq!(after_verify["running_inline_verify"], 0);
        assert_eq!(after_verify["running_ipc"], 1);
        assert_eq!(after_verify["running_foreground"], 1);

        ipc_counter.fetch_sub(1, Ordering::AcqRel);
        let drained = worker.drain_status().expect("drain status after ipc");
        assert_eq!(drained["running_inline_verify"], 0);
        assert_eq!(drained["running_ipc"], 0);
        assert_eq!(drained["running_foreground"], 0);

        worker.shell.close().await;
    }

    #[tokio::test]
    async fn worker_mode_stdin_eof_drains_in_flight_ipc_inline_verify_before_closing_shell() {
        use agyrs_mcp::ipc::client::try_forward_tool_in_dir;
        use agyrs_shell::env::detect_bash;
        use serde_json::Map;

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let base = std::env::temp_dir().join(format!(
            "agyrs-session-worker-eof-ipc-drain-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        let ipc_dir = base.join("ipc");
        std::fs::create_dir_all(&ws).expect("mkdir ws");
        std::fs::create_dir_all(&ipc_dir).expect("mkdir ipc");
        let _guard = TempDirGuard(base.clone());

        let target_file = ws.join("target.txt");
        let started_marker = ws.join("verify_started.txt");
        let done_marker = ws.join("verify_done.txt");
        std::fs::write(&target_file, "before\n").expect("seed target.txt");

        let has_bash = detect_bash(false, Duration::from_secs(5), CancellationToken::new())
            .await
            .is_ok();
        let verify_cmd = if has_bash {
            "echo started > verify_started.txt && sleep 0.4 && echo done > verify_done.txt"
        } else {
            "echo started > verify_started.txt && ping -n 2 127.0.0.1 > nul && echo done > verify_done.txt"
        };

        let (stdin_client, stdin_server) = tokio::io::duplex(4096);
        let (stdout_server, _stdout_client) = tokio::io::duplex(4096);
        let registry = Registry::select(Profile::All, None, None, false).expect("valid profile");
        let serve_task = tokio::spawn(serve_io(
            BufReader::new(stdin_server),
            stdout_server,
            registry,
            Some(ws.clone()),
            Some(IpcServerOptions {
                runtime_dir: Some(ipc_dir.clone()),
                initial_roots: Some(vec![ws.clone()]),
                plugin_root: None,
                process_creation_100ns: None,
                ..IpcServerOptions::default()
            }),
            true,
            CancellationToken::new(),
        ));

        let discovery_ready = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let found = std::fs::read_dir(&ipc_dir).ok().is_some_and(|entries| {
                    entries.flatten().any(|entry| {
                        entry.file_name().to_str().is_some_and(|name| {
                            name.starts_with("session-") && name.ends_with(".json")
                        })
                    })
                });
                if found {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            discovery_ready.is_ok(),
            "worker IPC discovery file must appear"
        );

        let mut args = Map::new();
        args.insert(
            "edits".to_string(),
            json!([{
                "path": "target.txt",
                "hunks": [{ "target": "before", "replacement": "after" }]
            }]),
        );
        args.insert("verify".to_string(), json!(verify_cmd));
        args.insert("rollback_on_verify_fail".to_string(), json!(true));

        let ws_for_ipc = ws.clone();
        let ipc_dir_for_ipc = ipc_dir.clone();
        let ipc_task = tokio::spawn(async move {
            try_forward_tool_in_dir(
                "apply_edits",
                &args,
                &ws_for_ipc,
                9_800,
                30,
                Some(&ipc_dir_for_ipc),
            )
            .await
        });

        let verify_started = tokio::time::timeout(Duration::from_secs(5), async {
            while !started_marker.is_file() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            verify_started.is_ok(),
            "inline verify subprocess must start"
        );
        assert!(
            !done_marker.exists(),
            "inline verify should still be running when worker stdin hits EOF"
        );

        // Simulate supervisor closing worker stdin during Blue-Green swap while IPC verify is in flight.
        drop(stdin_client);

        let ipc_out = tokio::time::timeout(Duration::from_secs(10), ipc_task)
            .await
            .expect("IPC apply_edits timed out")
            .expect("IPC task join")
            .expect("IPC call must be handled rather than falling back");
        assert!(
            !ipc_out.is_error,
            "in-flight IPC apply_edits --verify must complete without being killed or rolled back: {}",
            ipc_out.text
        );
        assert!(
            ipc_out.text.contains("Verify [PASS"),
            "expected Verify [PASS badge in IPC output: {}",
            ipc_out.text
        );
        assert!(
            done_marker.is_file(),
            "inline verify command must finish writing completion marker"
        );
        assert_eq!(
            std::fs::read_to_string(&target_file).expect("read target.txt"),
            "after\n",
            "committed edit must remain intact without spurious rollback"
        );

        let serve_res = tokio::time::timeout(Duration::from_secs(10), serve_task)
            .await
            .expect("serve_io must exit cleanly after draining IPC")
            .expect("serve_io task join");
        assert!(serve_res.is_ok(), "serve_io returned error: {serve_res:?}");
    }

    #[tokio::test]
    async fn unified_session_demotes_analyze_tools_from_mcp_while_keeping_ipc_only_code_dispatch() {
        let (all, all_ctx) = test_session(Profile::All);
        let listed: Vec<String> = all
            .list_tools()
            .into_iter()
            .filter_map(|v| v["name"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(listed.len(), 15);
        assert!(listed.contains(&"rename_symbol".to_string()));
        assert!(!listed.iter().any(|n| matches!(
            n.as_str(),
            "diff_impact"
                | "dep_graph"
                | "affected_tests"
                | "symbol_refs"
                | "repo_map"
                | "pack_context"
        )));
        assert!(all.code.has_ipc_tool("diff_impact"));
        assert!(all.code.has_ipc_tool("dep_graph"));
        assert!(all.code.has_ipc_tool("affected_tests"));
        assert!(all.code.has_ipc_tool("symbol_refs"));
        assert!(all.code.has_ipc_tool("repo_map"));
        assert!(all.code.has_ipc_tool("pack_context"));
        assert!(!all.code.has_tool("diff_impact"));
        assert!(!all.code.has_tool("dep_graph"));
        assert!(!all.code.has_tool("affected_tests"));
        assert!(!all.code.has_tool("symbol_refs"));
        assert!(!all.code.has_tool("repo_map"));
        assert!(!all.code.has_tool("pack_context"));

        for (call_name, expected) in [
            ("diff_impact", "agyrs diff-impact"),
            ("agyrs_agyrs_diff_impact", "agyrs diff-impact"),
            ("dep_graph", "agyrs dep-graph"),
            ("agyrs_agyrs_dep_graph", "agyrs dep-graph"),
            ("affected_tests", "agyrs affected-tests"),
            ("agyrs_agyrs_affected_tests", "agyrs affected-tests"),
            ("symbol_refs", "agyrs refs"),
            ("agyrs_agyrs_symbol_refs", "agyrs refs"),
            ("repo_map", "agyrs repo-map"),
            ("agyrs_agyrs_repo_map", "agyrs repo-map"),
            ("pack_context", "agyrs pack"),
            ("agyrs_agyrs_pack_context", "agyrs pack"),
        ] {
            let res = all
                .call_tool(call_name.to_string(), json!({}), all_ctx.clone())
                .await;
            assert_eq!(res["isError"], json!(true), "{call_name}: {res}");
            let msg = res["content"][0]["text"].as_str().unwrap_or("");
            assert!(
                msg.contains("moved to CLI") && msg.contains(expected),
                "{call_name}: {msg}"
            );
        }
        all.shell.close().await;

        let (code_ro, _) = test_session_with_options(Profile::Code, true, false);
        assert_eq!(code_ro.list_tools().len(), 7);
        assert!(code_ro.code.has_tool("changes"));
        assert!(code_ro.code.has_tool("inspect"));
        assert!(code_ro.code.has_tool("trace"));
        assert!(!code_ro.code.has_tool("verify_delta"));
        assert!(!code_ro.code.has_tool("code_actions"));
        assert!(code_ro.code.has_ipc_tool("diff_impact"));
        assert!(code_ro.code.has_ipc_tool("dep_graph"));
        assert!(code_ro.code.has_ipc_tool("affected_tests"));
        assert!(code_ro.code.has_ipc_tool("symbol_refs"));
        assert!(code_ro.code.has_ipc_tool("repo_map"));
        assert!(code_ro.code.has_ipc_tool("pack_context"));
        code_ro.shell.close().await;

        let (shell, _) = test_session(Profile::Shell);
        assert!(!shell.code.has_ipc_tool("diff_impact"));
        assert!(!shell.code.has_ipc_tool("dep_graph"));
        shell.shell.close().await;
    }

    #[tokio::test]
    async fn migrated_cli_tool_hints_accept_both_hyphenated_and_underscored_names() {
        let (all, ctx) = test_session(Profile::All);
        for (call_name, expected) in [
            ("doctor", "agyrs doctor --json"),
            ("agyrs_agyrs_doctor", "agyrs doctor --json"),
            ("port-listeners", "agyrs port-listeners <PORT> --json"),
            ("port_listeners", "agyrs port-listeners <PORT> --json"),
            (
                "agyrs_agyrs_port-listeners",
                "agyrs port-listeners <PORT> --json",
            ),
            ("file-locks", "agyrs file-locks <PATH> --json"),
            ("file_locks", "agyrs file-locks <PATH> --json"),
            ("agyrs_agyrs_file-locks", "agyrs file-locks <PATH> --json"),
            ("diff-impact", "agyrs diff-impact"),
            ("diff_impact", "agyrs diff-impact"),
            ("agyrs_agyrs_diff-impact", "agyrs diff-impact"),
            ("dep-graph", "agyrs dep-graph"),
            ("dep_graph", "agyrs dep-graph"),
            ("agyrs_agyrs_dep-graph", "agyrs dep-graph"),
            ("affected-tests", "agyrs affected-tests"),
            ("affected_tests", "agyrs affected-tests"),
            ("agyrs_agyrs_affected-tests", "agyrs affected-tests"),
            ("symbol-refs", "agyrs refs"),
            ("symbol_refs", "agyrs refs"),
            ("refs", "agyrs refs"),
            ("agyrs_agyrs_symbol-refs", "agyrs refs"),
            ("repo-map", "agyrs repo-map"),
            ("repo_map", "agyrs repo-map"),
            ("agyrs_agyrs_repo-map", "agyrs repo-map"),
            ("pack-context", "agyrs pack"),
            ("pack_context", "agyrs pack"),
            ("pack", "agyrs pack"),
            ("agyrs_agyrs_pack-context", "agyrs pack"),
        ] {
            let res = all
                .call_tool(call_name.to_string(), json!({}), ctx.clone())
                .await;
            assert_eq!(res["isError"], json!(true), "{call_name}: {res}");
            let msg = res["content"][0]["text"].as_str().unwrap_or("");
            assert!(
                msg.contains("moved to CLI") && msg.contains(expected),
                "{call_name}: {msg}"
            );
        }

        let unknown = all
            .call_tool("nonexistent_tool".to_string(), json!({}), ctx)
            .await;
        assert_eq!(unknown["isError"], json!(true));
        let unknown_msg = unknown["content"][0]["text"].as_str().unwrap_or("");
        assert!(!unknown_msg.contains("moved to CLI"), "{unknown_msg}");
        assert!(
            unknown_msg.contains("Tool nonexistent_tool not found"),
            "{unknown_msg}"
        );
        all.shell.close().await;
    }

    #[tokio::test]
    async fn drain_status_and_restore_worker_roots_preserve_workspace_and_active_roots() {
        use agyrs_core::paths::canonicalize_best_effort;

        let base = std::env::temp_dir().join(format!(
            "agyrs-session-restore-roots-{}",
            std::process::id()
        ));
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        let missing = base.join("missing-dir");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&repo_a).expect("mkdir repo_a");
        std::fs::create_dir_all(&repo_b).expect("mkdir repo_b");

        let (plain, _) = test_session_with_worker(Profile::All, false);
        assert!(
            !plain.restore_worker_roots(vec![repo_a.clone()], vec![repo_b.clone()]),
            "non-worker session must reject restore_worker_roots"
        );
        plain.shell.close().await;

        let (peer, _driver) = create_peer();
        let registry = Registry::select(Profile::All, None, None, false).expect("valid profile");
        let worker_no_ws = UnifiedSession::new(peer, registry, None, true);
        assert!(worker_no_ws.restore_worker_roots(
            vec![repo_a.clone(), repo_b.clone()],
            vec![repo_b.clone(), missing.clone(), repo_b.clone()],
        ));

        let canon_a = canonicalize_best_effort(&repo_a)
            .to_string_lossy()
            .into_owned();
        let canon_b = canonicalize_best_effort(&repo_b)
            .to_string_lossy()
            .into_owned();
        let normalize_list = |vals: &Value| -> Vec<String> {
            vals.as_array()
                .expect("array")
                .iter()
                .filter_map(|v| v.as_str())
                .map(|s| {
                    canonicalize_best_effort(std::path::Path::new(s))
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        };

        let status = worker_no_ws.drain_status().expect("worker drain_status");
        let ws_roots = normalize_list(&status["workspace_roots"]);
        assert_eq!(ws_roots, vec![canon_a.clone(), canon_b.clone()]);
        let active_roots = normalize_list(&status["active_roots"]);
        assert!(
            active_roots
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&canon_b)),
            "expected seeded repo_b in active_roots: {active_roots:?}"
        );
        assert!(
            !active_roots
                .iter()
                .any(|r| r.to_ascii_lowercase().contains("missing-dir")),
            "non-existent path must not be seeded: {active_roots:?}"
        );
        worker_no_ws.shell.close().await;

        let (peer2, _driver2) = create_peer();
        let registry2 = Registry::select(Profile::All, None, None, false).expect("valid profile");
        let worker_locked = UnifiedSession::new(peer2, registry2, Some(repo_a.clone()), true);
        let initial_locked_roots: Vec<PathBuf> = worker_locked.roots_rx.borrow().clone();
        assert!(worker_locked.restore_worker_roots(vec![repo_b.clone()], vec![repo_b.clone()]));
        assert_eq!(
            *worker_locked.roots_rx.borrow(),
            initial_locked_roots,
            "explicit --workspace must keep workspace roots locked"
        );
        let locked_status = worker_locked.drain_status().expect("locked drain_status");
        let locked_active = normalize_list(&locked_status["active_roots"]);
        assert!(
            locked_active
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&canon_b)),
            "active_roots must still be seeded when --workspace is set: {locked_active:?}"
        );
        worker_locked.shell.close().await;

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn worker_restore_roots_preserves_session_default_root_and_ephemeral_checkpoints() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let base = std::env::temp_dir().join(format!(
            "agyrs-session-default-root-restore-{}",
            std::process::id()
        ));
        let repo = base.join("repo");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&repo).expect("mkdir repo");

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let mut client_reader = BufReader::new(client_read);
        let registry = Registry::select(Profile::All, None, None, false).expect("valid profile");
        let exit = CancellationToken::new();
        let serve_task = tokio::spawn(serve_io(
            BufReader::new(server_read),
            server_write,
            registry,
            None,
            None,
            true,
            exit.clone(),
        ));

        let reqs = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"agyrs/restoreRoots","params":{"workspace_roots":[],"active_roots":[],"session_default_root":repo.to_string_lossy()}}),
            json!({"jsonrpc":"2.0","id":3,"method":"agyrs/drainStatus","params":{}}),
        ];
        for req in reqs {
            client_write
                .write_all(format!("{req}\n").as_bytes())
                .await
                .expect("write rpc");
        }
        client_write.flush().await.expect("flush");

        let mut line = String::new();
        let mut drain_reply = None;
        for _ in 0..3 {
            line.clear();
            let n =
                tokio::time::timeout(Duration::from_secs(3), client_reader.read_line(&mut line))
                    .await
                    .expect("reply timeout")
                    .expect("read line");
            assert!(n > 0, "unexpected EOF");
            let parsed: Value = serde_json::from_str(line.trim()).expect("valid json");
            if parsed["id"] == 3 {
                drain_reply = Some(parsed);
            }
        }
        let drain = drain_reply.expect("drainStatus reply");
        assert_eq!(drain["result"]["has_checkpoints"], false);
        assert_eq!(
            drain["result"]["session_default_root"].as_str(),
            Some(repo.to_string_lossy().as_ref())
        );

        drop(client_write);
        drop(client_reader);
        exit.cancel();
        let res = tokio::time::timeout(Duration::from_secs(5), serve_task)
            .await
            .expect("serve_io finish")
            .expect("join");
        assert!(res.is_ok(), "serve_io failed: {res:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn shared_worker_multi_root_guard_allows_single_blocks_ambiguous_and_permits_explicit_or_inferred()
     {
        let base = std::env::temp_dir().join(format!(
            "agyrs-session-multi-root-guard-{}",
            std::process::id()
        ));
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(repo_a.join("src")).expect("mkdir repo_a");
        std::fs::create_dir_all(repo_b.join("src")).expect("mkdir repo_b");
        let file_b = repo_b.join("src").join("lib.rs");
        let diag_b = repo_b.join("src").join("note.txt");
        std::fs::write(&file_b, "pub fn shared_guard_marker() -> usize { 1 }\n")
            .expect("write file_b");
        std::fs::write(&diag_b, "plain text diagnostic target\n").expect("write diag_b");

        let (peer, _driver) = create_peer();
        let registry = Registry::select(Profile::All, None, None, false).expect("valid profile");
        let session = UnifiedSession::new(peer.clone(), registry, None, true);
        let ctx = RequestContext {
            cancel: CancellationToken::new(),
            progress_token: None,
            peer,
            modern_2026: true,
            entered_at: Instant::now(),
        };

        // 1. Single root pins session default without ambiguity; drain_status emits [].
        session
            .shell
            .workspace()
            .register_session_roots(std::slice::from_ref(&repo_a));
        let single_drain = session.drain_status().expect("drain status");
        assert_eq!(single_drain["ambiguous_session_roots"], json!([]));
        assert_eq!(
            single_drain["session_default_root"].as_str(),
            Some(repo_a.to_string_lossy().as_ref())
        );

        let single_cp = session
            .call_tool(
                "checkpoint".to_string(),
                json!({"action": "list"}),
                ctx.clone(),
            )
            .await;
        let single_cp_text = single_cp["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            !single_cp_text.contains("multiple workspaces are active"),
            "single root must allow omitted cwd: {single_cp}"
        );

        // 2. Registering second root flips state to ambiguous and clears session_default_root.
        session
            .shell
            .workspace()
            .register_session_roots(std::slice::from_ref(&repo_b));
        let amb_drain = session.drain_status().expect("ambiguous drain status");
        assert!(amb_drain["session_default_root"].is_null());
        let amb_arr = amb_drain["ambiguous_session_roots"]
            .as_array()
            .expect("ambiguous_session_roots array");
        assert_eq!(amb_arr.len(), 2);

        // 3. Omitted/relative cwd without inferred abs targets must be rejected.
        for (tool, args) in [
            ("checkpoint", json!({"action": "list"})),
            ("analyze", json!({"action": "repo_map"})),
            (
                "batch_search",
                json!({"queries": [{"type": "text", "pattern": "shared_guard_marker", "path": "src"}]}),
            ),
            (
                "read_slices",
                json!({
                    "cwd": "src",
                    "slices": [{"path": file_b.to_string_lossy(), "start_line": 1, "end_line": 1}]
                }),
            ),
        ] {
            let res = session.call_tool(tool.to_string(), args, ctx.clone()).await;
            assert_eq!(res["isError"], json!(true), "{tool}: {res}");
            let txt = res["content"][0]["text"].as_str().unwrap_or("");
            assert!(
                txt.contains("Error: multiple workspaces are active on this shared MCP server"),
                "{tool}: {txt}"
            );
        }

        // Shell exec with omitted cwd must return CWD_REQUIRED carrying multiple-workspace reason.
        let exec_res = session
            .call_tool(
                "exec".to_string(),
                json!({"command": "echo hi"}),
                ctx.clone(),
            )
            .await;
        assert_eq!(exec_res["isError"], json!(true), "{exec_res}");
        let exec_payload: Value =
            serde_json::from_str(exec_res["content"][0]["text"].as_str().unwrap_or("{}")).unwrap();
        assert_eq!(exec_payload["error_code"], "CWD_REQUIRED", "{exec_payload}");
        assert!(
            exec_payload["stderr"]
                .as_str()
                .unwrap_or("")
                .starts_with("Multiple workspaces are active on this shared MCP server"),
            "{exec_payload}"
        );

        // 4. Explicit absolute cwd and inferred absolute targets must pass through the guard.
        let explicit_search = session
            .call_tool(
                "batch_search".to_string(),
                json!({
                    "cwd": repo_b.to_string_lossy(),
                    "queries": [{"type": "text", "pattern": "shared_guard_marker"}]
                }),
                ctx.clone(),
            )
            .await;
        let explicit_txt = explicit_search["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            !explicit_txt.contains("multiple workspaces are active"),
            "{explicit_search}"
        );
        assert!(
            explicit_txt.contains("shared_guard_marker"),
            "{explicit_search}"
        );

        let inferred_read = session
            .call_tool(
                "read_slices".to_string(),
                json!({
                    "slices": [{"path": file_b.to_string_lossy(), "start_line": 1, "end_line": 1}]
                }),
                ctx.clone(),
            )
            .await;
        assert_eq!(inferred_read["isError"], json!(false), "{inferred_read}");
        assert!(
            inferred_read["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("shared_guard_marker"),
            "{inferred_read}"
        );

        let inferred_diag = session
            .call_tool(
                "analyze".to_string(),
                json!({
                    "action": "diagnostics",
                    "path": diag_b.to_string_lossy()
                }),
                ctx.clone(),
            )
            .await;
        assert!(
            !inferred_diag["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("multiple workspaces are active"),
            "{inferred_diag}"
        );

        // Omitted cwd + absolute edit target in repo_b must resolve to repo_b (never fall back to safe process_cwd).
        let inferred_edit = session
            .call_tool(
                "apply_edits".to_string(),
                json!({
                    "dry_run": true,
                    "edits": [{
                        "path": file_b.to_string_lossy(),
                        "target": "shared_guard_marker",
                        "replacement": "updated_guard_marker"
                    }]
                }),
                ctx.clone(),
            )
            .await;
        assert_eq!(inferred_edit["isError"], json!(false), "{inferred_edit}");
        assert!(
            inferred_edit["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("Dry run validated 1 file(s)"),
            "{inferred_edit}"
        );

        // Cross-repo targets spanning repo_a and repo_b under shared parent `base` must be rejected.
        let file_a = repo_a.join("a.txt");
        std::fs::write(&file_a, "marker_a\n").expect("write file_a");
        let cross_repo_edit = session
            .call_tool(
                "apply_edits".to_string(),
                json!({
                    "dry_run": true,
                    "edits": [
                        {
                            "path": file_a.to_string_lossy(),
                            "target": "marker_a",
                            "replacement": "marker_a_2"
                        },
                        {
                            "path": file_b.to_string_lossy(),
                            "target": "shared_guard_marker",
                            "replacement": "marker_b_2"
                        }
                    ]
                }),
                ctx,
            )
            .await;
        assert_eq!(cross_repo_edit["isError"], json!(true), "{cross_repo_edit}");
        assert!(
            cross_repo_edit["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("Error: multiple workspaces are active on this shared MCP server"),
            "{cross_repo_edit}"
        );

        session.shell.close().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn worker_restore_roots_preserves_ambiguous_roots_and_2025_client_roots_bypass_guard() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let base = std::env::temp_dir().join(format!(
            "agyrs-session-ambiguous-restore-{}",
            std::process::id()
        ));
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&repo_a).expect("mkdir repo_a");
        std::fs::create_dir_all(&repo_b).expect("mkdir repo_b");
        let file_a = repo_a.join("a.txt");
        std::fs::write(&file_a, "fn_a\n").expect("write a.txt");

        // Part A: worker restoreRoots restores ambiguous_session_roots across reload.
        {
            let (client_io, server_io) = tokio::io::duplex(32 * 1024);
            let (server_read, server_write) = tokio::io::split(server_io);
            let (client_read, mut client_write) = tokio::io::split(client_io);
            let mut client_reader = BufReader::new(client_read);
            let registry =
                Registry::select(Profile::All, None, None, false).expect("valid profile");
            let exit = CancellationToken::new();
            let serve_task = tokio::spawn(serve_io(
                BufReader::new(server_read),
                server_write,
                registry,
                None,
                None,
                true,
                exit.clone(),
            ));

            let reqs = [
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{}}}),
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                json!({
                    "jsonrpc":"2.0","id":2,"method":"agyrs/restoreRoots",
                    "params":{
                        "workspace_roots":[],
                        "active_roots":[],
                        "ambiguous_session_roots":[repo_a.to_string_lossy(), repo_b.to_string_lossy()]
                    }
                }),
                json!({"jsonrpc":"2.0","id":3,"method":"agyrs/drainStatus","params":{}}),
                json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"checkpoint","arguments":{"action":"list"}}}),
            ];
            for req in reqs {
                client_write
                    .write_all(format!("{req}\n").as_bytes())
                    .await
                    .expect("write rpc");
            }
            client_write.flush().await.expect("flush");

            let mut line = String::new();
            let mut drain_reply = None;
            let mut call_reply = None;
            for _ in 0..4 {
                line.clear();
                let n = tokio::time::timeout(
                    Duration::from_secs(3),
                    client_reader.read_line(&mut line),
                )
                .await
                .expect("reply timeout")
                .expect("read line");
                assert!(n > 0, "unexpected EOF");
                let parsed: Value = serde_json::from_str(line.trim()).expect("valid json");
                if parsed["id"] == 3 {
                    drain_reply = Some(parsed);
                } else if parsed["id"] == 4 {
                    call_reply = Some(parsed);
                }
            }

            let drain = drain_reply.expect("drainStatus reply");
            assert!(drain["result"]["session_default_root"].is_null(), "{drain}");
            let restored_amb = drain["result"]["ambiguous_session_roots"]
                .as_array()
                .expect("ambiguous_session_roots array");
            assert_eq!(restored_amb.len(), 2, "{drain}");

            let cp_res = call_reply.expect("checkpoint reply");
            assert_eq!(cp_res["result"]["isError"], json!(true), "{cp_res}");
            assert!(
                cp_res["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("multiple workspaces are active"),
                "{cp_res}"
            );

            drop(client_write);
            drop(client_reader);
            exit.cancel();
            let res = tokio::time::timeout(Duration::from_secs(5), serve_task)
                .await
                .expect("serve_io finish")
                .expect("join");
            assert!(res.is_ok(), "serve_io failed: {res:?}");
        }

        // Part B: 2025 client supporting `roots/list` resolves `workspace_for` even on `analyze`
        // (`diagnostics`/`semantic_refs`) with explicit `cwd` (proving `needs_sibling_roots`),
        // and never gets blocked by stale `ambiguous_session_roots`.
        {
            let (client_io, server_io) = tokio::io::duplex(32 * 1024);
            let (server_read, server_write) = tokio::io::split(server_io);
            let (client_read, mut client_write) = tokio::io::split(client_io);
            let mut client_reader = BufReader::new(client_read);
            let registry =
                Registry::select(Profile::All, None, None, false).expect("valid profile");
            let exit = CancellationToken::new();
            let serve_task = tokio::spawn(serve_io(
                BufReader::new(server_read),
                server_write,
                registry,
                None,
                None,
                true,
                exit.clone(),
            ));

            for req in [
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{"roots":{}}}}),
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                json!({
                    "jsonrpc":"2.0","id":2,"method":"agyrs/restoreRoots",
                    "params":{"workspace_roots":[],"active_roots":[],"ambiguous_session_roots":[repo_a.to_string_lossy(), repo_b.to_string_lossy()]}
                }),
            ] {
                client_write
                    .write_all(format!("{req}\n").as_bytes())
                    .await
                    .expect("write init");
            }
            client_write.flush().await.expect("flush init");

            let mut line = String::new();
            for _ in 0..2 {
                line.clear();
                let n = tokio::time::timeout(
                    Duration::from_secs(3),
                    client_reader.read_line(&mut line),
                )
                .await
                .expect("init reply timeout")
                .expect("read line");
                assert!(n > 0);
            }

            let call = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "analyze",
                    "arguments": {
                        "action": "semantic_refs",
                        "cwd": repo_a.to_string_lossy(),
                        "path": file_a.to_string_lossy(),
                        "symbol": "fn_a"
                    }
                }
            });
            client_write
                .write_all(format!("{call}\n").as_bytes())
                .await
                .expect("write analyze call");
            client_write.flush().await.expect("flush analyze call");

            let mut saw_roots_list = false;
            let mut analyze_reply = None;
            let uri_a = agyrs_core::paths::path_to_file_uri(&repo_a);
            let uri_b = agyrs_core::paths::path_to_file_uri(&repo_b);
            while analyze_reply.is_none() {
                line.clear();
                let n = tokio::time::timeout(
                    Duration::from_secs(5),
                    client_reader.read_line(&mut line),
                )
                .await
                .expect("rpc loop timeout")
                .expect("read line");
                assert!(n > 0, "unexpected EOF");
                let msg: Value = serde_json::from_str(line.trim()).expect("valid json");
                if msg.get("method").and_then(Value::as_str) == Some("roots/list") {
                    saw_roots_list = true;
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": {
                            "roots": [
                                {"uri": uri_a, "name": "repo-a"},
                                {"uri": uri_b, "name": "repo-b"}
                            ]
                        }
                    });
                    client_write
                        .write_all(format!("{resp}\n").as_bytes())
                        .await
                        .expect("write roots/list reply");
                    client_write.flush().await.expect("flush roots/list reply");
                } else if msg.get("id") == Some(&json!(3)) {
                    analyze_reply = Some(msg);
                }
            }

            assert!(
                saw_roots_list,
                "analyze semantic_refs with explicit cwd must still request sibling roots on 2025 client"
            );
            let reply = analyze_reply.expect("analyze reply");
            assert!(
                !reply["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("multiple workspaces are active"),
                "{reply}"
            );

            drop(client_write);
            drop(client_reader);
            exit.cancel();
            let res = tokio::time::timeout(Duration::from_secs(5), serve_task)
                .await
                .expect("serve_io finish")
                .expect("join");
            assert!(res.is_ok(), "serve_io failed: {res:?}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
