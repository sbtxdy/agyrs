//! Unified connection lifetime. Both engines use the shell peer and its workspace resolver.
use crate::edit_backend::{AgyrsVerifyCompactor, windows_edit_services};
use crate::registry::{Engine, Registry};
pub(crate) use crate::session_helpers::observe_host_exit;
use crate::session_helpers::{
    build_execution_config, build_unified_capabilities, format_unknown_tool_error,
    resolve_ambiguous_roots_guard, sync_hook_policy_for_roots,
};
use agyrs_core::limits::HostKind;
use agyrs_core::mcp_proto::CallTurn;
use agyrs_core::paths::should_request_roots_for_args;
use agyrs_mcp::ipc::server::IpcServerOptions;
use agyrs_mcp::protocol::{
    CodeTools, ToolCallOverrides, ToolListCache, parse_tool_arguments_owned, tool_result_for_host,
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
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

mod ipc;

pub(crate) const SHUTDOWN_CLEANUP_TIMEOUT_SECS: u64 = 15;

struct UnifiedSession {
    registry: Registry,
    tools_json_cache: ToolListCache,
    shell: Arc<McpSession>,
    code: Arc<CodeTools>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    workspace: Option<PathBuf>,
    read_only_dirs: Vec<PathBuf>,
    written_policy_hashes: Mutex<HashSet<(PathBuf, String)>>,
    plugin_root: Option<PathBuf>,
}

impl UnifiedSession {
    #[cfg(test)]
    fn new(peer: PeerHandle, registry: Registry, workspace: Option<PathBuf>) -> Self {
        Self::with_read_only_dirs(peer, registry, workspace, Vec::new())
    }

    fn with_read_only_dirs(
        peer: PeerHandle,
        registry: Registry,
        workspace: Option<PathBuf>,
        read_only_dirs: Vec<PathBuf>,
    ) -> Self {
        let tool_filter = registry.shell_filter();
        let reachable_exits =
            agyrs_shell::shared::tools::ReachableExits::from_tool_filter(&tool_filter);
        let execution_config = build_execution_config(reachable_exits, &read_only_dirs);
        let plugin_root = detect_plugin_root_from_exe();
        let checks = Arc::new(AgyrsVerifyCompactor::default());
        let shell = McpSession::with_config(
            peer,
            McpSessionConfig {
                execution_config,
                tool_filter,
                default_workspace: workspace.clone(),
                plugin_root: plugin_root.clone(),
                output_compactor: Some(
                    Arc::clone(&checks) as Arc<dyn agyrs_shell::session::BuildOutputCompactor>
                ),
                ..McpSessionConfig::default()
            },
        );
        let allow = registry.can_execute();
        let edits = windows_edit_services(
            Arc::clone(shell.execution()),
            allow,
            registry.find("log_read").is_some(),
        )
        .with_read_only_dirs(read_only_dirs.clone());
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
        checks.bind_roots(
            roots_rx.clone(),
            workspace.clone(),
            Arc::clone(code.sessions()),
        );
        Self {
            shell,
            code: Arc::new(code),
            roots_rx,
            registry,
            workspace,
            read_only_dirs,
            written_policy_hashes: Mutex::new(HashSet::new()),
            plugin_root,
            tools_json_cache: ToolListCache::default(),
        }
    }

    fn tools_json_pair(&self) -> &(String, String) {
        self.tools_json_cache
            .get_or_init(self.shell.host_profile(), |host| {
                self.registry.definitions_reusing_code(&self.code, host)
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
}

impl McpHandler for UnifiedSession {
    fn reserve_tool_call(&self, name: &str, args: &Value) -> Option<CallTurn> {
        let entry = self.registry.find(name)?;
        match entry.engine {
            Engine::Shell => self.shell.reserve_tool_call(entry.name, args),
            Engine::Code(_) => None,
        }
    }
    fn report_cancelled_tool(&self, name: &str, args: &Value) -> bool {
        self.registry
            .find(name)
            .is_some_and(|entry| match entry.engine {
                Engine::Code(spec) => !spec.read_only,
                Engine::Shell => self.shell.report_cancelled_tool(entry.name, args),
            })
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
        let host = self.shell.host_profile().kind;
        const CWD: &str = "Always pass absolute cwd when the tool accepts it.";
        const ROUTE: &str =
            "analyze(action=task_context,symbol[,def_file]). Fixes: query. Deps: pack_context.";
        let has_analyze = self.registry.find("analyze").is_some();
        if host == HostKind::Antigravity {
            let mut hints = "Pass absolute cwd.".to_owned();
            if has_analyze {
                hints.push(' ');
                hints.push_str(ROUTE);
            }
            if self.registry.can_execute() {
                hints.push_str(" Shell unsandboxed, full user permissions.");
            }
            return Some(Cow::Owned(hints));
        }
        let mut sections = Vec::new();
        let has_code = self.registry.has_code();
        let codex_code = host == HostKind::Codex && has_code;
        if has_code {
            if codex_code {
                // The Code Mode namespace preview can cut off arguments and result handling.
                if has_analyze {
                    sections.push(
                        "Deps: analyze(action=pack_context,paths,from_deps=2). Impact: analyze(cwd,action=task_context,symbol[,def_file])."
                            .to_owned(),
                    );
                }
                sections.push("One small file: one read.".to_owned());
                sections.push("Batch reads per absolute cwd.".to_owned());
                sections.push("text(r.structuredContent?.text ?? r.content).".to_owned());
            }
            let tools = self
                .registry
                .tool_names()
                .into_iter()
                .filter(|name| !Registry::is_shell_name(name))
                .collect::<Vec<_>>()
                .join(", ");
            sections.push(if codex_code {
                let mode = if self.registry.can_edit() {
                    "Edit"
                } else {
                    "Read-only"
                };
                format!("{mode}: {tools}.")
            } else if self.registry.can_edit() {
                format!("Inspect and edit workspace source (tools: {tools}).")
            } else {
                format!("Inspect workspace source (read-only; tools: {tools}).")
            });
            if codex_code {
                if self.registry.find("batch_search").is_some() {
                    sections.push(
                        "Unknown path? Use batch_search for topic globs and literal text together. Test paths can reveal the module. Try plain words there before guessing identifiers. Batch exact callee names and missing details."
                            .to_owned(),
                    );
                }
                if has_analyze {
                    sections.push(
                        "Use analyze(action=symbol_refs,symbol,def_file) for aliases. For production only pass exclude_tests=true to analyze. Reuse inline calls and import hints. Check gaps and ambiguities. Fixes use query."
                            .to_owned(),
                    );
                }
                if self.registry.find("read_slices").is_some() {
                    sections.push(
                        "Use one read_slices for gaps across files. Group symbols per file, one slice per range. Prefer a hit line + small radius, including post-edit checks."
                            .to_owned(),
                    );
                }
                sections.push(
                    "Discover tools together. Use Promise.all for independent reads across tools in one JS call. Long results: store(key,r) then load(key)."
                        .to_owned(),
                );
            }
        }
        if self.registry.has_shell() {
            sections.push(crate::guides::shell_instructions_for(
                &self.registry.shell_filter(),
            ));
        }
        if !codex_code {
            sections.push(CWD.to_string());
        }
        let names = crate::guides::enabled_prompt_names(&self.registry, host);
        if !names.is_empty() {
            sections.push(format!("Guides (MCP prompts): {}.", names.join(", ")));
        }
        Some(Cow::Owned(sections.join(" ")))
    }

    fn initialize_capabilities(&self) -> Value {
        let has_guides =
            !crate::guides::enabled_prompt_names(&self.registry, self.shell.host_profile().kind)
                .is_empty();
        let shell_caps = self
            .registry
            .has_shell()
            .then(|| self.shell.initialize_capabilities());
        build_unified_capabilities(has_guides, shell_caps)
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
                    let host = self.shell.host_profile().for_tool(entry.name);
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
                        read_soft_bytes: host.read_soft_bytes(entry.name),
                        entered_at: Some(ctx.entered_at),
                        client_workspace_roots,
                        cancel: Some(ctx.cancel),
                        ..Default::default()
                    };
                    let mut output = agyrs_mcp::ipc::broker::resident_call(
                        self.code.call(entry.name, args, root, call),
                    )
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
) -> io::Result<()> {
    agyrs_lsp::LspManager::global().enable_external_changes();
    // A roots/list workspace is not known yet. Its first checkpoint open
    // performs the same periodic sweep after resolving the workspace boundary.
    let checkpoint_sweep = workspace
        .clone()
        .map(|root| tokio::task::spawn_blocking(move || agyrs_edits::sweep_orphan_tx_dirs(&root)));
    drop(tokio::task::spawn_blocking(
        agyrs_core::spill::sweep_stale_spill_dirs,
    ));
    let (_watch, host_exit) = observe_host_exit(true);
    let result = serve_io_with_read_only(
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        registry,
        ServeIoConfig {
            workspace,
            read_only_dirs,
            ipc_options: ipc.then(IpcServerOptions::default),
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
}

#[cfg(test)]
async fn serve_io<R, W>(
    reader: R,
    writer: W,
    registry: Registry,
    workspace: Option<PathBuf>,
    ipc_options: Option<IpcServerOptions>,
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
    } = cfg;
    let (peer, driver) = create_peer();
    let session = Arc::new(UnifiedSession::with_read_only_dirs(
        peer.clone(),
        registry,
        workspace,
        read_only_dirs,
    ));
    if let Some(ref ws) = session.workspace {
        session.sync_hook_policy_for_roots(std::slice::from_ref(ws));
    } else {
        let initial_roots = session.roots_rx.borrow().clone();
        session.sync_hook_policy_for_roots(&initial_roots);
    }
    let listener = ipc::start_listener(&session, ipc_options).await;
    let shell_shutdown = peer.shutdown_token();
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
    // Close running process trees as soon as the wire closes, while existing code calls unwind
    // their verify/rollback transactions.
    // Draining an unrelated search cannot delay cleanup.
    let shell = Arc::clone(&session.shell);
    let cleanup_shutdown = shell_shutdown.clone();
    let cleanup = tokio::spawn(async move {
        cleanup_shutdown.cancelled().await;
        shell.close().await;
    });
    let result = driver
        .run_with_output_shutdown(reader, writer, session, output_shutdown)
        .await;
    peer.shutdown();
    if let Some(handle) = listener {
        handle.shutdown().await;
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
