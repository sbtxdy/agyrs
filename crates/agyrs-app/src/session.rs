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
        if !self.registry.has_code() {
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
        let mut code_prefix = if self.registry.can_edit() {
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
        if !self.registry.can_execute() {
            code_prefix.push_str(" Always pass absolute cwd when the tool accepts it.");
        }
        if !self.registry.has_shell() {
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
            .registry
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
        crate::guides::list_prompts(&self.registry, self.shell.host_profile().kind)
    }
    fn get_prompt(&self, name: &str) -> Result<Value, RpcError> {
        crate::guides::get_prompt(&self.registry, name, self.shell.host_profile().kind)
    }

    fn list_resources(&self) -> Value {
        crate::guides::list_resources(&self.registry, self.shell.host_profile().kind)
    }
    fn list_resource_templates(&self) -> Value {
        json!({ "resourceTemplates": [] })
    }
    fn read_resource(&self, uri: &str) -> Result<Value, RpcError> {
        crate::guides::read_resource(&self.registry, uri, self.shell.host_profile().kind)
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
    let listener = if session.registry.has_code()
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
mod tests;
