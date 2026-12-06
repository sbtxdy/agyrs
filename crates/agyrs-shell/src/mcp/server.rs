//! MCP session composition, seven-tool dispatch (filtered by [`ToolFilter`]), `agyrs-shell-guide`
//! prompt, diagnostic workspace resolution, and coordinated shutdown.

use crate::exec::Heartbeat;
use crate::jobs::{JobRegistry, ReadJobRequest, RegistryLimits};
use crate::mcp::progress::McpHeartbeat;
use crate::mcp::resources::{list_resource_templates, list_resources, read_resource};
use crate::mcp::responses::{
    compact_text_budget, is_tool_level_error_payload, tool_error_json, tool_invalid_params,
    tool_not_found, tool_ok_json, tool_read_ok_json,
};
use crate::mcp::schemas::{
    ParsedJobKill, parse_exec_args, parse_exec_batch_args, parse_job_kill_args,
    parse_job_list_args, parse_job_start_args, parse_job_wait_args, parse_log_read_args,
    tool_definitions_for, tool_definitions_result_json_for,
};
use crate::mcp::workspace::{McpWorkspaceResolver, RootsFetcher};
use crate::session::{
    BatchRequest, BuildOutputCompactor, ExecuteRequest, ExecutionService, ExecutionServiceConfig,
};
use crate::shared::limits::{
    ROOTS_CACHE_TTL_MS, ROOTS_LIST_CHANGED_CACHE_TTL_MS, ROOTS_TIMEOUT_MS,
};
use crate::shared::settings::use_compact;
use crate::shared::tools::{
    READ_ONLY_SHELL_GUIDE, ReachableExits, ToolFilter, instructions_for, shell_guide_body,
};
use agyrs_core::mcp_proto::{McpHandler, PeerHandle, RequestContext, RpcError};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::OnceCell;

const PROMPT_NAME: &str = "agyrs-shell-guide";
const PROMPT_TITLE: &str = "How to drive the Windows shell through agyrs-shell";
const PROMPT_DESCRIPTION: &str = "Call this prompt once to load the exact calling rules for exec, batches, background jobs, and paging.";
const READ_ONLY_PROMPT_DESCRIPTION: &str =
    "Read-only rules for log_read, job_wait, job_list, and CLI diagnostics.";
enum ExecCall {
    Single(ExecuteRequest),
    Batch(BatchRequest),
}

/// Optional overrides when constructing an [`McpSession`] (including `--tools`/`--eager-tools`).
pub struct McpSessionConfig {
    pub execution_config: Option<ExecutionServiceConfig>,
    pub tool_filter: ToolFilter,
    pub default_workspace: Option<PathBuf>,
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
    instructions: Cow<'static, str>,
    tools_list_json: String,
    modern_2026: AtomicBool,
    workspace: McpWorkspaceResolver,
    execution: Arc<ExecutionService>,
    close_once: OnceCell<()>,
}

impl McpSession {
    /// Construct a production MCP session bound to `peer`.
    pub fn new(peer: PeerHandle) -> Arc<Self> {
        Self::with_config(peer, McpSessionConfig::default())
    }

    /// Construct an MCP session with explicit overrides (e.g. custom [`ToolFilter`] or TTL).
    pub fn with_config(peer: PeerHandle, cfg: McpSessionConfig) -> Arc<Self> {
        let fetcher = cfg
            .roots_fetcher
            .unwrap_or_else(|| default_roots_fetcher(peer.clone()));
        let workspace = McpWorkspaceResolver::with_ttls_and_workspace(
            fetcher,
            false,
            cfg.workspace_ttl,
            cfg.workspace_list_changed_ttl,
            cfg.workspace_timeout,
            cfg.default_workspace,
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
        let instructions = instructions_for(&cfg.tool_filter);
        let tools_list_json = tool_definitions_result_json_for(&cfg.tool_filter);

        Arc::new(Self {
            peer,
            tool_filter: cfg.tool_filter,
            instructions,
            tools_list_json,
            modern_2026: AtomicBool::new(false),
            workspace,
            execution,
            close_once: OnceCell::new(),
        })
    }

    pub fn workspace(&self) -> &McpWorkspaceResolver {
        &self.workspace
    }

    pub fn execution(&self) -> &Arc<ExecutionService> {
        &self.execution
    }

    fn can_execute(&self) -> bool {
        self.tool_filter.is_enabled("exec")
            || self.tool_filter.is_enabled("exec_batch")
            || self.tool_filter.is_enabled("job_start")
    }

    /// Idempotently close the session: abort workspace lookups, stop diagnostics and all active
    /// execution trees/jobs, drain WSL guards, and flush pending audit writes.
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
            .unwrap_or_else(|msg| tool_invalid_params(name, &msg))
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
            "exec_batch" => {
                let req = parse_exec_batch_args(arguments)?;
                self.run_exec(ExecCall::Batch(req), ctx).await
            }
            "log_read" => {
                let req = parse_log_read_args(arguments)?;
                self.run_read(req, ctx, false).await
            }
            "job_wait" => {
                let req = parse_job_wait_args(arguments)?;
                self.run_read(req, ctx, true).await
            }
            "job_list" => {
                let req = parse_job_list_args(arguments)?;
                let payload = self.execution.list_jobs(&req, compact_text_budget(None));
                Ok(tool_ok_json(payload, None, false))
            }
            "job_kill" => {
                let parsed = parse_job_kill_args(arguments, !use_compact(None))?;
                let payload = match parsed {
                    ParsedJobKill::Single(req) => self.execution.stop_job(&req).await,
                    ParsedJobKill::Batch(req) => self.execution.stop_jobs(&req).await,
                };
                if is_tool_level_error_payload(&payload) {
                    Ok(tool_error_json(payload, None))
                } else {
                    Ok(tool_ok_json(payload, None, false))
                }
            }
            other => Ok(tool_not_found(other)),
        }
    }

    fn make_heartbeat(&self, ctx: &RequestContext) -> Option<McpHeartbeat> {
        let sink = ctx.peer.notification_sink(ctx.cancel.clone());
        McpHeartbeat::from_token(ctx.progress_token.clone(), sink, ctx.cancel.clone())
    }

    async fn run_exec(&self, call: ExecCall, ctx: RequestContext) -> Result<Value, String> {
        let screen_budget = compact_text_budget(None);
        let allow_roots = !ctx.modern_2026;
        let hb = self.make_heartbeat(&ctx);
        let hb_ref = hb.as_ref().map(|h| h as &dyn Heartbeat);
        let payload = match call {
            ExecCall::Single(req) => {
                self.execution
                    .execute_with_roots(req, ctx.cancel, hb_ref, screen_budget, allow_roots)
                    .await?
            }
            ExecCall::Batch(req) => {
                self.execution
                    .execute_batch_with_roots(req, ctx.cancel, hb_ref, screen_budget, allow_roots)
                    .await?
            }
        };
        drop(hb);
        if is_tool_level_error_payload(&payload) {
            Ok(tool_error_json(payload, None))
        } else {
            Ok(tool_ok_json(payload, None, false))
        }
    }

    async fn run_read(
        &self,
        req: ReadJobRequest,
        ctx: RequestContext,
        use_heartbeat: bool,
    ) -> Result<Value, String> {
        let prepared = self.execution.prepare_read(&req)?;
        let screen_budget = compact_text_budget(None);
        let hb = use_heartbeat.then(|| self.make_heartbeat(&ctx)).flatten();
        let hb_ref = hb.as_ref().map(|h| h as &dyn Heartbeat);
        let result = self
            .execution
            .read_prepared(&req, prepared, ctx.cancel, hb_ref, screen_budget)
            .await;
        drop(hb);
        if is_tool_level_error_payload(&result) {
            return Ok(tool_error_json(result, None));
        }
        let omit_unselected =
            !req.wait_for_output && req.offset_bytes.is_none() && req.stderr_offset_bytes.is_none();
        Ok(tool_read_ok_json(result, None, omit_unselected, req.stream))
    }
}

impl McpHandler for McpSession {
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

    fn list_tools_raw_json(&self) -> Option<&str> {
        Some(&self.tools_list_json)
    }

    fn server_name(&self) -> &'static str {
        crate::shared::PACKAGE_NAME
    }

    fn instructions(&self) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(&self.instructions))
    }

    fn list_prompts(&self) -> Value {
        let description = if self.can_execute() {
            PROMPT_DESCRIPTION
        } else {
            READ_ONLY_PROMPT_DESCRIPTION
        };
        json!({
            "prompts": [{
                "name": PROMPT_NAME,
                "title": PROMPT_TITLE,
                "description": description,
            }],
        })
    }

    fn get_prompt(&self, name: &str) -> Result<Value, RpcError> {
        if name != PROMPT_NAME {
            return Err(RpcError::invalid_params(format!("Prompt {name} not found")));
        }
        let (description, body) = if self.can_execute() {
            let raw_body = shell_guide_body();
            let body = match raw_body.find("\n## References") {
                Some(pos) => raw_body[..pos].trim(),
                None => raw_body,
            };
            (PROMPT_DESCRIPTION, body)
        } else {
            (READ_ONLY_PROMPT_DESCRIPTION, READ_ONLY_SHELL_GUIDE)
        };
        Ok(json!({
            "description": description,
            "messages": [{
                "role": "user",
                "content": {
                    "type": "text",
                    "text": body,
                },
            }],
        }))
    }

    fn call_tool(
        &self,
        name: String,
        arguments: Value,
        ctx: RequestContext,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + '_>> {
        Box::pin(async move { self.dispatch_tool(&name, arguments, ctx).await })
    }

    fn list_resources(&self) -> Value {
        list_resources()
    }

    fn list_resource_templates(&self) -> Value {
        list_resource_templates()
    }

    fn read_resource(&self, uri: &str) -> Result<Value, RpcError> {
        read_resource(uri)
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
