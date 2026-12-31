//! MCP session composition, tool dispatch (filtered by [`ToolFilter`]),
//! diagnostic workspace resolution, and coordinated shutdown.

use crate::exec::Heartbeat;
use crate::jobs::{JobRegistry, ReadJobRequest, RegistryLimits};
use crate::mcp::job_pages::JobPages;
use crate::mcp::progress::McpHeartbeat;
use crate::mcp::responses::{
    compact_text_budget, is_tool_level_error_payload, tool_error_json_for_host,
    tool_invalid_params, tool_not_found, tool_ok_json, tool_read_ok_json,
};
use crate::mcp::schemas::{
    ParsedJobKill, parse_exec_args, parse_exec_batch_args, parse_job_kill_args,
    parse_job_list_args, parse_job_start_args, parse_job_wait_args, parse_log_read_args,
    tool_definitions_for,
};
use crate::mcp::workspace::{McpWorkspaceResolver, RootsFetcher};
use crate::session::{
    BatchRequest, BuildOutputCompactor, ExecuteRequest, ExecutionService, ExecutionServiceConfig,
};
use crate::shared::limits::{
    ROOTS_CACHE_TTL_MS, ROOTS_LIST_CHANGED_CACHE_TTL_MS, ROOTS_TIMEOUT_MS,
};
use crate::shared::present::ShellWireBudget;
use crate::shared::settings::{configured_structured_content, use_compact};
use crate::shared::tools::{ReachableExits, ToolFilter};
use agyrs_core::limits::{HostKind, HostProfile};
use agyrs_core::mcp_proto::{CallTurn, McpHandler, PeerHandle, RequestContext};
use serde_json::{Value, json};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::OnceCell;

enum ExecCall {
    Single(ExecuteRequest),
    Batch(BatchRequest),
}

/// Optional overrides when constructing an [`McpSession`] (including `--tools`/`--eager-tools`).
pub struct McpSessionConfig {
    pub execution_config: Option<ExecutionServiceConfig>,
    pub tool_filter: ToolFilter,
    pub default_workspace: Option<PathBuf>,
    pub plugin_root: Option<PathBuf>,
    pub workspace_ttl: Duration,
    pub workspace_list_changed_ttl: Duration,
    pub workspace_timeout: Duration,
    pub roots_fetcher: Option<RootsFetcher>,
    pub output_compactor: Option<Arc<dyn BuildOutputCompactor>>,
}

impl Default for McpSessionConfig {
    fn default() -> Self {
        Self {
            execution_config: None,
            tool_filter: ToolFilter::default(),
            default_workspace: None,
            plugin_root: None,
            workspace_ttl: Duration::from_millis(ROOTS_CACHE_TTL_MS),
            workspace_list_changed_ttl: Duration::from_millis(ROOTS_LIST_CHANGED_CACHE_TTL_MS),
            workspace_timeout: Duration::from_millis(ROOTS_TIMEOUT_MS),
            roots_fetcher: None,
            output_compactor: None,
        }
    }
}

/// Complete MCP session coordinating workspace `roots/list`, diagnostics, job registry,
/// tool exposure filtering, and execution orchestration.
pub struct McpSession {
    peer: PeerHandle,
    tool_filter: ToolFilter,
    modern_2026: AtomicBool,
    workspace: McpWorkspaceResolver,
    execution: Arc<ExecutionService>,
    job_pages: JobPages,
    close_once: OnceCell<()>,
    #[cfg(test)]
    job_kill_completed: tokio::sync::Notify,
}

impl McpSession {
    /// Construct an MCP session with explicit overrides (e.g. custom [`ToolFilter`] or TTL).
    pub fn with_config(peer: PeerHandle, cfg: McpSessionConfig) -> Arc<Self> {
        let fetcher = cfg
            .roots_fetcher
            .unwrap_or_else(|| default_roots_fetcher(peer.clone()));
        let workspace = McpWorkspaceResolver::with_ttls_workspace_and_plugin(
            fetcher,
            false,
            cfg.workspace_ttl,
            cfg.workspace_list_changed_ttl,
            cfg.workspace_timeout,
            cfg.default_workspace,
            cfg.plugin_root,
        );
        let reachable_exits = ReachableExits::from_tool_filter(&cfg.tool_filter);
        let mut exec_cfg = cfg.execution_config.unwrap_or_else(|| {
            let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
                reachable_exits,
                ..RegistryLimits::default()
            }));
            let audit_target = jobs.limits().audit_target.clone();
            ExecutionServiceConfig {
                jobs,
                audit_target,
                reachable_exits: Some(reachable_exits),
                ..ExecutionServiceConfig::default()
            }
        });
        if exec_cfg.reachable_exits.is_none() {
            exec_cfg.reachable_exits = Some(reachable_exits);
        }
        if exec_cfg.output_compactor.is_none() {
            exec_cfg.output_compactor = cfg.output_compactor;
        }
        exec_cfg.workspace = Arc::new(workspace.clone());
        let execution = ExecutionService::with_config(exec_cfg);

        Arc::new(Self {
            peer,
            tool_filter: cfg.tool_filter,
            modern_2026: AtomicBool::new(false),
            workspace,
            execution,
            job_pages: JobPages::default(),
            close_once: OnceCell::new(),
            #[cfg(test)]
            job_kill_completed: tokio::sync::Notify::new(),
        })
    }

    #[cfg(test)]
    pub(super) fn job_kill_pending(&self, job_id: &str) -> bool {
        self.execution
            .jobs()
            .get_job(job_id)
            .is_some_and(|job| job.handle.is_kill_pending())
    }

    #[cfg(test)]
    pub(super) async fn wait_for_job_kill_completion(&self) {
        self.job_kill_completed.notified().await;
    }

    pub fn host_profile(&self) -> HostProfile {
        self.execution.host_profile()
    }

    fn screen_budget(&self) -> Option<usize> {
        compact_text_budget(self.host_profile())
    }

    fn wire_budget(&self) -> ShellWireBudget {
        let host = self.host_profile();
        let include_structured =
            configured_structured_content().unwrap_or(host.kind != HostKind::Codex);
        ShellWireBudget::new(host.inline_max_bytes, include_structured, use_compact(None))
    }

    fn read_wire_budget(&self, req: &ReadJobRequest) -> ShellWireBudget {
        let selected = match req.stream {
            Some(crate::jobs::StreamSelection::Stdout) => Some("stdout"),
            Some(crate::jobs::StreamSelection::Stderr) => Some("stderr"),
            Some(crate::jobs::StreamSelection::Both) | None => None,
        };
        self.wire_budget().with_selected_stream(selected)
    }

    pub fn workspace(&self) -> &McpWorkspaceResolver {
        &self.workspace
    }

    pub fn execution(&self) -> &Arc<ExecutionService> {
        &self.execution
    }

    /// Idempotently close the session: abort workspace lookups, stop diagnostics and all active
    /// execution trees/jobs, and flush pending audit writes.
    pub async fn close(&self) {
        let _ = self
            .close_once
            .get_or_init(|| async {
                self.workspace.close();
                self.peer.shutdown();
                self.execution.close().await;
            })
            .await;
    }

    async fn dispatch_tool(&self, name: &str, arguments: Value, ctx: RequestContext) -> Value {
        self.dispatch_tool_inner(name, arguments, ctx)
            .await
            .unwrap_or_else(|msg| {
                tool_invalid_params(name, &msg, self.host_profile().inline_max_bytes)
            })
    }

    async fn dispatch_tool_inner(
        &self,
        name: &str,
        arguments: Value,
        ctx: RequestContext,
    ) -> Result<Value, String> {
        if !self.tool_filter.is_enabled(name) {
            return Ok(tool_not_found(name));
        }
        match name {
            "exec" => {
                let req = parse_exec_args(arguments)?;
                self.run_exec(ExecCall::Single(req), ctx).await
            }
            "job_start" => {
                let req = parse_job_start_args(arguments)?;
                self.run_exec(ExecCall::Single(req), ctx).await
            }
            "exec_batch" if !arguments["result_cursor"].is_null() => {
                let token = super::schemas::parse_batch_page_args(arguments)?;
                Ok(self.action_result(self.execution.read_batch_page(&token)?))
            }
            "exec_batch" => {
                let req = parse_exec_batch_args(arguments)?;
                self.run_exec(ExecCall::Batch(req), ctx).await
            }
            "log_read" => {
                let req = parse_log_read_args(arguments)?;
                self.run_read(req, ctx, false).await
            }
            "job_wait" if !arguments["job_ids"].is_null() => {
                let req = super::schemas::parse_multi_wait(arguments)?;
                let hb = Self::make_heartbeat(&ctx);
                let result = crate::jobs::wait_for_exits(
                    self.execution.jobs(),
                    req.job_ids,
                    req.mode.as_deref().unwrap_or("all"),
                    req.wait_ms
                        .unwrap_or(crate::shared::limits::DEFAULT_JOB_WAIT_MS),
                    ctx.cancel,
                    hb.as_ref().map(|beat| beat as &dyn Heartbeat),
                    self.wire_budget(),
                )
                .await;
                Ok(tool_ok_json(result, self.host_profile()))
            }
            "job_wait" => {
                let req = parse_job_wait_args(arguments)?;
                self.run_read(req, ctx, true).await
            }
            "job_list" => {
                let req = parse_job_list_args(arguments)?;
                let payload = if let Some(token) = &req.result_cursor {
                    self.job_pages.read(token)?
                } else {
                    let wire = self.wire_budget().without_structured();
                    let snapshot =
                        req.summaries(self.execution.jobs(), self.screen_budget(), Some(wire));
                    self.job_pages.first(snapshot, wire)
                };
                Ok(tool_ok_json(payload, self.host_profile()))
            }
            "job_kill" => {
                let parsed = parse_job_kill_args(arguments, !use_compact(None))?;
                if ctx.cancel.is_cancelled() {
                    return Ok(self.action_result(json!({ "cancelled": true })));
                }
                // Request cancellation only suppresses this RPC response. Do not pass the
                // request token into a process-tree stop after validation and dispatch.
                let payload = match parsed {
                    ParsedJobKill::Single(req) => self.execution.stop_job(&req).await,
                    ParsedJobKill::Batch(req) => {
                        self.execution
                            .stop_jobs_with_wire(&req, self.wire_budget())
                            .await
                    }
                };
                #[cfg(test)]
                self.job_kill_completed.notify_one();
                Ok(self.action_result(payload))
            }
            other => Ok(tool_not_found(other)),
        }
    }

    fn make_heartbeat(ctx: &RequestContext) -> Option<McpHeartbeat> {
        let sink = ctx.peer.notification_sink(ctx.cancel.clone());
        McpHeartbeat::from_token(ctx.progress_token.clone(), sink, ctx.cancel.clone())
    }

    async fn run_exec(&self, call: ExecCall, ctx: RequestContext) -> Result<Value, String> {
        let screen_budget = self.screen_budget();
        let wire_budget = Some(self.wire_budget());
        let allow_roots = !ctx.modern_2026;
        let hb = Self::make_heartbeat(&ctx);
        let hb_ref = hb.as_ref().map(|h| h as &dyn Heartbeat);
        let payload = match call {
            ExecCall::Single(req) => {
                self.execution
                    .execute_with_roots_and_wire(
                        req,
                        ctx.cancel,
                        hb_ref,
                        screen_budget,
                        wire_budget,
                        allow_roots,
                    )
                    .await?
            }
            ExecCall::Batch(mut req) => {
                // Pin a relative/default path before computing a continuation identity. A
                // new root on the next call must not inherit the previous root's outputs.
                self.bind_batch_workspace(&mut req, &ctx).await?;
                self.execution
                    .execute_batch_with_roots_and_wire(
                        req,
                        ctx.cancel,
                        hb_ref,
                        screen_budget,
                        wire_budget,
                        allow_roots,
                    )
                    .await?
            }
        };
        drop(hb);
        Ok(self.action_result(payload))
    }

    fn action_result(&self, payload: Value) -> Value {
        if is_tool_level_error_payload(&payload) {
            tool_error_json_for_host(payload, None, self.host_profile())
        } else {
            tool_ok_json(payload, self.host_profile())
        }
    }

    async fn bind_batch_workspace(
        &self,
        req: &mut BatchRequest,
        ctx: &RequestContext,
    ) -> Result<(), String> {
        use crate::shared::win_path::{
            is_drive_relative, is_msys_drive_path, is_self_contained_windows_cwd,
        };
        let mut base = None;
        for item in &mut req.commands {
            let cwd = item
                .cwd
                .as_deref()
                .or(req.cwd.as_deref())
                .unwrap_or_default();
            if is_self_contained_windows_cwd(cwd)
                || is_msys_drive_path(cwd.trim())
                || is_drive_relative(cwd.trim())
            {
                continue;
            }
            if base.is_none() {
                let resolved = self
                    .workspace
                    .resolve_for_diagnostic_with_roots(
                        !ctx.modern_2026,
                        ctx.cancel.clone(),
                        ctx.peer.shutdown_token(),
                    )
                    .await;
                match resolved {
                    Ok(ws) if !ws.cwd_required => base = Some(ws.path),
                    _ => return Ok(()), // Ordinary admission reports per-item workspace errors.
                }
            }
            if let Ok(path) = crate::exec::normalize_windows_cwd(cwd, base.as_deref()) {
                item.cwd = Some(path.to_string_lossy().into_owned());
            }
        }
        Ok(())
    }

    async fn run_read(
        &self,
        req: ReadJobRequest,
        ctx: RequestContext,
        use_heartbeat: bool,
    ) -> Result<Value, String> {
        let prepared = self.execution.prepare_read(&req)?;
        let screen_budget = self.screen_budget();
        let wire_budget = Some(self.read_wire_budget(&req));
        let hb = use_heartbeat.then(|| Self::make_heartbeat(&ctx)).flatten();
        let hb_ref = hb.as_ref().map(|h| h as &dyn Heartbeat);
        let result = self
            .execution
            .read_prepared_with_wire(
                &req,
                prepared,
                ctx.cancel,
                hb_ref,
                screen_budget,
                wire_budget,
            )
            .await;
        drop(hb);
        if is_tool_level_error_payload(&result) {
            return Ok(tool_error_json_for_host(result, None, self.host_profile()));
        }
        let forward_paged =
            req.wait_for_output || req.offset_bytes.is_some() || req.stderr_offset_bytes.is_some();
        let omit_unselected = !forward_paged;
        Ok(tool_read_ok_json(
            result,
            self.host_profile(),
            omit_unselected,
            req.stream,
            forward_paged,
        ))
    }
}

impl McpHandler for McpSession {
    fn reserve_tool_call(&self, name: &str, args: &Value) -> Option<CallTurn> {
        let _ = (name, args);
        None
    }

    fn report_cancelled_tool(&self, name: &str, args: &Value) -> bool {
        let _ = (name, args);
        false
    }

    fn on_client_info(&self, name: &str) {
        self.execution.on_client_info(name);
    }

    fn on_initialize(&self, client_supports_roots: bool, client_roots_list_changed: bool) {
        self.workspace
            .set_roots_capabilities(client_supports_roots, client_roots_list_changed);
    }

    fn on_roots_list_changed(&self) {
        self.workspace.invalidate();
    }

    fn on_protocol_era(&self, modern_2026: bool) {
        self.modern_2026.store(modern_2026, Ordering::Release);
        if modern_2026 {
            self.workspace.set_roots_capabilities(false, false);
        }
    }

    fn is_modern_2026(&self) -> bool {
        self.modern_2026.load(Ordering::Acquire)
    }

    fn list_tools(&self) -> Vec<Value> {
        tool_definitions_for(&self.tool_filter)
    }

    fn server_name(&self) -> &'static str {
        crate::shared::PACKAGE_NAME
    }

    fn call_tool(
        &self,
        name: String,
        arguments: Value,
        ctx: RequestContext,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + '_>> {
        Box::pin(async move { self.dispatch_tool(&name, arguments, ctx).await })
    }
}

fn default_roots_fetcher(peer: PeerHandle) -> RootsFetcher {
    Arc::new(move |timeout, cancel| {
        let peer = peer.clone();
        Box::pin(async move {
            let result = peer
                .send_request("roots/list", json!({}), timeout, cancel)
                .await
                .map_err(|err| err.to_string())?;
            let uris = result
                .get("roots")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            item.get("uri").and_then(Value::as_str).map(str::to_string)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Ok(uris)
        })
    })
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
