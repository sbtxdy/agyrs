//! Standalone code-only server retained for library callers and protocol tests.
//! The agyrs binary serves both engines through UnifiedSession.

use super::{
    CodeTools, IpcDispatchRejection, McpHandler, PeerHandle, RegisteredTool, RequestContext,
    RpcClientError, RpcError, SERVER_NAME, SERVER_VERSION, ToolCallOverrides, ToolListCache,
    create_peer, is_file_write_tool, parse_tool_arguments_owned, tool_needs_workspace_roots,
    tool_result_for_host,
};
use agyrs_core::ToolOutput;
use agyrs_core::limits::HostProfile;
use agyrs_core::paths::{file_uri_to_path, should_request_roots_for_args};
use parking_lot::Mutex as SyncMutex;
use serde_json::{Map, Value, json};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::watch;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct RootsCache {
    client_supports_roots: bool,
    roots_dirty: bool,
    workspace_locked: bool,
    default_root: Option<PathBuf>,
}

/// Standalone code-engine MCP server backed by the shared `agyrs_core::mcp_proto` transport.
pub struct McpServer {
    code: Arc<CodeTools>,
    host: SyncMutex<Option<HostProfile>>,
    tools_json_cache: ToolListCache,
    modern_protocol: AtomicBool,
    roots_state: SyncMutex<RootsCache>,
    roots_fetch_lock: tokio::sync::Mutex<()>,
    roots_tx: watch::Sender<Vec<PathBuf>>,
    roots_timeout: Duration,
}

impl McpServer {
    pub fn new(tools: Vec<RegisteredTool>) -> Self {
        let (roots_tx, _roots_rx) = watch::channel(Vec::new());
        Self {
            code: Arc::new(CodeTools::new(tools, true)),
            host: SyncMutex::new(HostProfile::environment_override()),
            tools_json_cache: ToolListCache::default(),
            modern_protocol: AtomicBool::new(false),
            roots_state: SyncMutex::new(RootsCache::default()),
            roots_fetch_lock: tokio::sync::Mutex::new(()),
            roots_tx,
            roots_timeout: Duration::from_millis(1000),
        }
    }

    pub fn host_profile(&self) -> HostProfile {
        let locked = *self.host.lock();
        locked.unwrap_or_else(|| HostProfile::resolve(""))
    }

    pub fn with_workspace_root_sync(mut self, enabled: bool) -> Self {
        Arc::get_mut(&mut self.code)
            .expect("server has not been shared")
            .track_workspace_engine = enabled;
        self
    }

    fn tools_json_pair(&self) -> &(String, String) {
        self.tools_json_cache
            .get_or_init(self.host_profile(), |host| self.definitions(host))
    }

    fn definitions(&self, host: HostProfile) -> Vec<Value> {
        let registered = HostProfile::resolve("");
        let has_analyze = self.code.has_tool("analyze");
        self.code
            .tools
            .iter()
            .map(|tool| tool.definition_for(registered, host, has_analyze))
            .collect()
    }

    pub fn with_default_root(self, default_root: Option<PathBuf>) -> Self {
        if let Some(root) = default_root {
            let mut st = self.roots_state.lock();
            st.workspace_locked = true;
            st.roots_dirty = false;
            st.default_root = Some(root.clone());
            drop(st);
            self.roots_tx.send_replace(vec![root]);
        }
        self
    }

    pub fn subscribe_roots(&self) -> watch::Receiver<Vec<PathBuf>> {
        self.roots_tx.subscribe()
    }

    pub fn code_tools(&self) -> Arc<CodeTools> {
        Arc::clone(&self.code)
    }

    #[cfg(test)]
    pub(crate) fn with_call_budget(mut self, budget: Duration) -> Self {
        Arc::get_mut(&mut self.code)
            .expect("server has not been shared")
            .call_budget = budget;
        self
    }

    pub fn default_workspace_root(&self) -> Option<PathBuf> {
        self.roots_state.lock().default_root.clone()
    }

    pub fn client_workspace_roots(&self) -> Vec<PathBuf> {
        self.roots_tx.borrow().clone()
    }

    async fn ensure_roots_if_needed(&self, peer: &PeerHandle, cancel: CancellationToken) {
        if peer.is_closed() {
            return;
        }
        let _fetch_guard = self.roots_fetch_lock.lock().await;
        let should_fetch = {
            let mut st = self.roots_state.lock();
            if st.workspace_locked || !st.client_supports_roots || !st.roots_dirty {
                false
            } else {
                st.roots_dirty = false;
                true
            }
        };
        if !should_fetch {
            return;
        }
        let result = match peer
            .send_request("roots/list", json!({}), self.roots_timeout, cancel)
            .await
        {
            Ok(result) => result,
            Err(RpcClientError::Cancelled) => {
                // Only per-request cancellation restores dirtiness; Timeout/Closed stay cleared
                // so unresponsive hosts do not stall every subsequent call.
                let mut st = self.roots_state.lock();
                if !st.workspace_locked && st.client_supports_roots {
                    st.roots_dirty = true;
                }
                return;
            }
            Err(_) => return,
        };
        if let Some(roots) = result.get("roots").and_then(Value::as_array) {
            let valid_roots: Vec<PathBuf> = roots
                .iter()
                .filter_map(|entry| {
                    let uri = entry.as_object()?.get("uri")?.as_str()?;
                    let path = file_uri_to_path(uri)?;
                    path.is_dir().then_some(path)
                })
                .collect();
            let locked = {
                let mut st = self.roots_state.lock();
                if st.workspace_locked {
                    true
                } else {
                    st.default_root = valid_roots.first().cloned();
                    false
                }
            };
            if !locked {
                self.roots_tx.send_replace(valid_roots);
            }
        }
    }
}

impl McpHandler for McpServer {
    fn on_client_info(&self, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = self.host.lock();
        if guard.is_none() {
            *guard = Some(HostProfile::resolve(trimmed));
        }
    }

    fn on_initialize(&self, client_supports_roots: bool, _client_roots_list_changed: bool) {
        let mut st = self.roots_state.lock();
        if st.workspace_locked {
            st.client_supports_roots = false;
            st.roots_dirty = false;
            return;
        }
        st.client_supports_roots = client_supports_roots;
        st.roots_dirty = client_supports_roots;
    }

    fn on_initialized(&self) {
        let mut st = self.roots_state.lock();
        if !st.workspace_locked && st.client_supports_roots {
            st.roots_dirty = true;
        }
    }

    fn on_roots_list_changed(&self) {
        self.on_initialized();
    }

    fn on_protocol_era(&self, modern_2026: bool) {
        self.modern_protocol.store(modern_2026, Ordering::Release);
    }

    fn is_modern_2026(&self) -> bool {
        self.modern_protocol.load(Ordering::Acquire)
    }

    fn require_initialize_object_params(&self) -> bool {
        false
    }

    fn supports_2026_on_initialize(&self) -> bool {
        false
    }

    fn initialize_capabilities(&self) -> Value {
        json!({"tools": {}})
    }

    fn server_name(&self) -> &'static str {
        SERVER_NAME
    }

    fn server_version(&self) -> &'static str {
        SERVER_VERSION
    }

    fn list_tools(&self) -> Vec<Value> {
        self.definitions(self.host_profile())
    }

    fn list_tools_raw_json(&self) -> Option<&str> {
        Some(&self.tools_json_pair().0)
    }

    fn list_tools_raw_json_2026(&self) -> Option<&str> {
        Some(&self.tools_json_pair().1)
    }

    fn prepare_arguments(&self, name: &str, arguments: Value) -> Result<Value, RpcError> {
        if !self.code.has_tool(name) {
            return Err(RpcError::invalid_params(format!("Unknown tool: {name}")));
        }
        parse_tool_arguments_owned(name, arguments)
            .map(Value::Object)
            .map_err(RpcError::invalid_params)
    }

    fn report_cancelled_tool(&self, name: &str, _args: &Value) -> bool {
        is_file_write_tool(name) || name == "checkpoint"
    }

    fn call_tool(
        &self,
        name: String,
        arguments: Value,
        ctx: RequestContext,
    ) -> Pin<Box<dyn Future<Output = Value> + Send + '_>> {
        Box::pin(async move {
            let args = match arguments {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            let needs_roots = tool_needs_workspace_roots(&name, &args);
            if !ctx.modern_2026 && (should_request_roots_for_args(&args) || needs_roots) {
                self.ensure_roots_if_needed(&ctx.peer, ctx.cancel.clone())
                    .await;
            }
            let default_root = self.default_workspace_root();
            let client_workspace_roots = if needs_roots {
                self.client_workspace_roots()
            } else {
                Vec::new()
            };
            let host = self.host_profile().for_tool(&name);
            let overrides = ToolCallOverrides {
                inline_max_bytes: Some(host.inline_max_bytes),
                read_soft_bytes: host.read_soft_bytes(&name),
                entered_at: Some(ctx.entered_at),
                client_workspace_roots,
                cancel: Some(ctx.cancel),
                ..Default::default()
            };
            let out = match self.code.call(&name, args, default_root, overrides).await {
                Ok(out) => out,
                Err(IpcDispatchRejection::ToolNotEnabled) => {
                    ToolOutput::err(format!("Unknown tool: {name}"))
                }
            };
            tool_result_for_host(out, host)
        })
    }
}

/// Runs `McpServer` over any async stdio/duplex pair using the shared bidirectional MCP transport.
pub async fn serve_stdio<R, W>(server: Arc<McpServer>, input: R, output: W)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (_peer, driver) = create_peer();
    let _ = driver.run(BufReader::new(input), output, server).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::limits::HostKind;

    #[test]
    fn standalone_cached_schemas_follow_host_budgets_and_keep_registration_capabilities() {
        let selection = ["apply_edits", "read_slices", "quick_outline"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut tools = crate::tools::register_tools_with_services(
            Some(&selection),
            false,
            None,
            crate::edit_services::EditServices::default().with_command_execution(false),
        );
        let custom = tools
            .iter_mut()
            .find(|tool| tool.name == "quick_outline")
            .expect("outline");
        custom.definition = json!({"name":"quick_outline", "description":"custom", "_meta":{
            "anthropic/alwaysLoad":true, "anthropic/other":1, "example/keep":true
        }});
        let server = McpServer::new(tools);
        for kind in [HostKind::Generic, HostKind::Codex, HostKind::Antigravity] {
            let host = HostProfile {
                kind,
                inline_max_bytes: kind.inline_default(),
            };
            *server.host.lock() = Some(host);
            let legacy: Value =
                serde_json::from_str(server.list_tools_raw_json().expect("legacy")).expect("JSON");
            let modern: Value =
                serde_json::from_str(server.list_tools_raw_json_2026().expect("modern"))
                    .expect("JSON");
            assert_eq!(legacy["tools"], modern["tools"]);
            assert_eq!(legacy["tools"], json!(server.list_tools()));
            let definitions = legacy["tools"].as_array().expect("tools");
            let tool = |name: &str| {
                definitions
                    .iter()
                    .find(|item| item["name"] == name)
                    .expect("tool")
            };
            let read = host.for_tool("read_slices");
            assert_eq!(
                tool("read_slices")["inputSchema"]["properties"]["max_chars"]["maximum"],
                read.inline_max_bytes
            );
            let edit = &tool("apply_edits")["inputSchema"]["properties"];
            assert!(edit.get("verify").is_none() && edit.get("format").is_none());
            let outline = tool("quick_outline");
            assert_eq!(outline["description"], "custom");
            assert_eq!(outline["_meta"]["example/keep"], true);
            assert_eq!(
                outline["_meta"].as_object().expect("metadata").len(),
                if kind == HostKind::Antigravity { 1 } else { 3 }
            );
        }
    }

    #[test]
    fn mcp_server_delayed_client_info_resolves_host_profile() {
        if std::env::var_os("AGYRS_HOST_PROFILE").is_some() {
            return;
        }
        let server = McpServer::new(Vec::new());
        assert_eq!(server.host_profile().kind, HostKind::Generic);
        server.on_client_info("");
        server.on_client_info("   ");
        assert_eq!(server.host_profile().kind, HostKind::Generic);
        server.on_client_info("codex-mcp-client");
        assert_eq!(server.host_profile().kind, HostKind::Codex);
        server.on_client_info("antigravity");
        assert_eq!(server.host_profile().kind, HostKind::Codex);
    }
}
