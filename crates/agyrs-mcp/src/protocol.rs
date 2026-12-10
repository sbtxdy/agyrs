//! MCP JSON-RPC 2.0 session adapter over shared `agyrs_core::mcp_proto` and `CodeTools` registry.

use agyrs_core::ToolOutput;
use agyrs_core::args::{parse_maybe_json_array, parse_maybe_string_or_json_array};
use agyrs_core::budget::clamp_tool_output_to_wire_bytes;
use agyrs_core::limits::{MCP_CALL_BUDGET_SEC, resolve_inline_max_bytes};
pub use agyrs_core::mcp_proto::{
    ALL_SUPPORTED_PROTOCOL_VERSIONS, DEFAULT_CACHE_TTL_MS, DEFAULT_PROTOCOL_VERSION,
    JSONRPC_UNSUPPORTED_PROTOCOL_VERSION as UNSUPPORTED_PROTOCOL_VERSION_CODE,
    META_PROTOCOL_VERSION_KEY, META_SERVER_INFO_KEY, McpHandler, PROTOCOL_VERSION_2026, PeerHandle,
    RequestContext, RpcClientError, RpcError, SUPPORTED_PROTOCOL_VERSIONS, create_peer,
};
use agyrs_core::paths::{
    canonicalize_best_effort, file_uri_to_path, find_git_root, normalize_abs_target,
    rel_posix_under, resolve_checked_path, should_request_roots_for_args,
};
use agyrs_core::workspace::WorkspaceEngine;
use parking_lot::{Mutex as SyncMutex, RwLock as SyncRwLock};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::watch;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

pub const SERVER_NAME: &str = "agyrs";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Default)]
pub struct ToolCallOverrides {
    pub mcp_response: bool,
    pub inline_max_bytes: Option<usize>,
    pub call_timeout_secs: Option<u64>,
    pub entered_at: Option<std::time::Instant>,
    pub client_workspace_roots: Vec<PathBuf>,
    pub cancel: Option<CancellationToken>,
    pub session_id: Option<String>,
}

/// Cancels a request-scoped child [`CancellationToken`] on drop so timed-out, cancelled, or
/// abandoned MCP tool futures stop background Rayon / blocking scan work immediately.
pub struct RequestWorkGuard {
    token: CancellationToken,
}

impl RequestWorkGuard {
    pub fn new(parent: Option<&CancellationToken>) -> Self {
        let token = match parent {
            Some(p) => p.child_token(),
            None => CancellationToken::new(),
        };
        Self { token }
    }

    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for RequestWorkGuard {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

/// Authorizes disjoint sibling roots from a multi-root MCP workspace when `cwd` itself lies
/// inside one of those roots. Never widens a single-root workspace, never lifts a sub-directory
/// `cwd` up to its own ancestor root, and never authorizes writes for an unrelated explicit `cwd`.
pub fn sibling_workspace_roots(cwd: &Path, client_roots: &[PathBuf]) -> Vec<PathBuf> {
    if client_roots.len() < 2 {
        return Vec::new();
    }
    let canon_cwd = canonicalize_best_effort(cwd);
    let mut valid = Vec::new();
    for root in client_roots {
        if !root.is_dir() {
            continue;
        }
        let canon = canonicalize_best_effort(root);
        if valid
            .iter()
            .any(|(_, existing): &(PathBuf, PathBuf)| canonical_paths_eq(existing, &canon))
        {
            continue;
        }
        valid.push((root.clone(), canon));
    }
    if valid.len() < 2 {
        return Vec::new();
    }
    let cwd_in_workspace = valid
        .iter()
        .any(|(_, canon)| rel_posix_under(canon, &canon_cwd).is_some());
    if !cwd_in_workspace {
        return Vec::new();
    }
    valid
        .into_iter()
        .filter(|(_, canon)| rel_posix_under(canon, &canon_cwd).is_none())
        .map(|(root, _)| root)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcDispatchRejection {
    ToolNotEnabled,
}

pub type BoxToolFuture = Pin<Box<dyn Future<Output = ToolOutput> + Send>>;
pub type ToolHandler = Arc<
    dyn Fn(Map<String, Value>, Option<PathBuf>, ToolCallOverrides) -> BoxToolFuture + Send + Sync,
>;
pub type RootsSyncHook = Arc<dyn Fn(&[PathBuf], &[PathBuf]) + Send + Sync>;

#[derive(Clone)]
pub struct RegisteredTool {
    pub name: String,
    pub definition: Value,
    pub handler: ToolHandler,
}

const MAX_ACTIVE_ROOTS: usize = 32;

fn extract_abs_targets_from_raw(raw: Option<&Value>) -> Option<Vec<PathBuf>> {
    let items = parse_maybe_string_or_json_array(Some(raw?)).ok()?;
    (!items.is_empty()).then(|| {
        items
            .iter()
            .map(|v| normalize_abs_target(Some(v)))
            .collect()
    })?
}

pub(crate) fn extract_abs_targets_for_tool(
    tool_name: &str,
    args: &Map<String, Value>,
) -> Option<Vec<PathBuf>> {
    match tool_name {
        "batch_search" | "read_slices" => {
            let key = if tool_name == "batch_search" {
                "queries"
            } else {
                "slices"
            };
            let items = parse_maybe_json_array(args.get(key)).ok()?;
            (!items.is_empty()).then(|| {
                items
                    .iter()
                    .map(|v| normalize_abs_target(v.as_object()?.get("path")))
                    .collect()
            })?
        }
        "apply_edits" => {
            let items = parse_maybe_json_array(args.get("edits")).ok()?;
            if items.is_empty() {
                return None;
            }
            let mut out = Vec::new();
            for entry in &items {
                let obj = entry.as_object()?;
                out.push(normalize_abs_target(obj.get("path"))?);
                if let Some(ren) = obj.get("rename_to")
                    && !ren.is_null()
                {
                    out.push(normalize_abs_target(Some(ren))?);
                }
            }
            if args.get("dry_run").and_then(Value::as_bool) != Some(true)
                && let Some(verify) = args.get("verify")
            {
                let cwd_val = match verify {
                    Value::String(s) if !s.trim().is_empty() => args.get("verify_cwd"),
                    Value::String(_) | Value::Null => None,
                    Value::Object(obj) => obj
                        .get("cwd")
                        .filter(|v| !v.is_null())
                        .or_else(|| args.get("verify_cwd")),
                    _ => return None,
                };
                if let Some(v) = cwd_val.filter(|v| {
                    !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
                }) {
                    out.push(normalize_abs_target(Some(v))?);
                }
            }
            Some(out)
        }
        "quick_outline" => extract_abs_targets_from_raw(args.get("paths")),
        "diff_impact" | "dep_graph" | "affected_tests" | "pack_context" | "checkpoint" => {
            extract_abs_targets_from_raw(args.get("paths"))
        }
        "symbol_refs" => {
            let mut out = Vec::new();
            let has_def = args.get("def_file").is_some_and(|v| {
                !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
            });
            if has_def {
                out.push(normalize_abs_target(args.get("def_file"))?);
            }
            if let Some(paths_val) = args.get("paths")
                && !paths_val.is_null()
                && !matches!(paths_val, Value::Array(a) if a.is_empty())
            {
                out.extend(extract_abs_targets_from_raw(Some(paths_val))?);
            }
            (!out.is_empty()).then_some(out)
        }
        "repo_map" => {
            let mut out = Vec::new();
            if let Some(paths_val) = args.get("paths")
                && !paths_val.is_null()
                && !matches!(paths_val, Value::Array(a) if a.is_empty())
            {
                out.extend(extract_abs_targets_from_raw(Some(paths_val))?);
            }
            if let Some(focus_val) = args.get("focus")
                && !focus_val.is_null()
                && !matches!(focus_val, Value::Array(a) if a.is_empty())
            {
                out.extend(extract_abs_targets_from_raw(Some(focus_val))?);
            }
            (!out.is_empty()).then_some(out)
        }
        "analyze" => {
            let mut out = Vec::new();
            if args.get("def_file").is_some_and(|v| {
                !v.is_null() && !matches!(v, Value::String(s) if s.trim().is_empty())
            }) {
                out.push(normalize_abs_target(args.get("def_file"))?);
            }
            for key in ["paths", "focus"] {
                if let Some(val) = args.get(key)
                    && !val.is_null()
                    && !matches!(val, Value::Array(a) if a.is_empty())
                {
                    out.extend(extract_abs_targets_from_raw(Some(val))?);
                }
            }
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

fn canonical_paths_eq(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

fn push_unique_candidate(out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    if seen.insert(path.clone()) {
        out.push(path);
    }
}

fn extract_candidate_roots_for_tool(
    tool_name: &str,
    args: &Map<String, Value>,
    default_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(trimmed) = args
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(dir) = normalize_abs_target(args.get("cwd"))
            .or_else(|| default_root.and_then(|root| resolve_checked_path(trimmed, root).ok()))
    {
        push_unique_candidate(&mut out, &mut seen, dir);
    }

    if let Some(targets) = extract_abs_targets_for_tool(tool_name, args) {
        for target in targets {
            let candidate = if target.is_dir() {
                target
            } else if let Some(parent) = target.parent().filter(|p| p.is_dir()) {
                parent.to_path_buf()
            } else {
                continue;
            };
            push_unique_candidate(&mut out, &mut seen, candidate);
            if out.len() >= MAX_ACTIVE_ROOTS {
                break;
            }
        }
    }

    if out.is_empty()
        && let Some(root) = default_root
    {
        out.push(root.to_path_buf());
    }
    out
}

fn format_budget_label(d: Duration) -> String {
    if d.subsec_nanos() == 0 {
        format!("{}s", d.as_secs())
    } else {
        format!("{}ms", d.as_millis())
    }
}

/// Code dispatch shared by stdio and authorized IPC clients, independent of transport or roots.
pub struct CodeTools {
    tools: Vec<RegisteredTool>,
    ipc_only_tools: Vec<RegisteredTool>,
    call_budget: Duration,
    command_execution_allowed: bool,
    track_workspace_engine: bool,
    active_roots: SyncMutex<Vec<PathBuf>>,
    seen_active_inputs: SyncMutex<HashSet<PathBuf>>,
    active_roots_tx: watch::Sender<Vec<PathBuf>>,
    ipc_roots_sync: SyncRwLock<Option<RootsSyncHook>>,
    ipc_sync_gate: SyncMutex<()>,
}

impl CodeTools {
    pub fn new(tools: Vec<RegisteredTool>, command_execution_allowed: bool) -> Self {
        let (active_roots_tx, _active_roots_rx) = watch::channel(Vec::new());
        Self {
            tools,
            ipc_only_tools: Vec::new(),
            call_budget: Duration::from_secs(MCP_CALL_BUDGET_SEC),
            command_execution_allowed,
            track_workspace_engine: false,
            active_roots: SyncMutex::new(Vec::new()),
            seen_active_inputs: SyncMutex::new(HashSet::new()),
            active_roots_tx,
            ipc_roots_sync: SyncRwLock::new(None),
            ipc_sync_gate: SyncMutex::new(()),
        }
    }

    pub fn with_ipc_only_tools(mut self, tools: Vec<RegisteredTool>) -> Self {
        self.ipc_only_tools = tools;
        self
    }

    pub fn with_workspace_root_sync(mut self, enabled: bool) -> Self {
        self.track_workspace_engine = enabled;
        self
    }

    fn find_ipc_tool(&self, name: &str) -> Option<&RegisteredTool> {
        self.tools
            .iter()
            .chain(self.ipc_only_tools.iter())
            .find(|tool| tool.name == name)
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool.name == name)
    }

    pub fn has_ipc_tool(&self, name: &str) -> bool {
        self.find_ipc_tool(name).is_some()
    }

    pub fn tool_definition(&self, name: &str) -> Option<&Value> {
        self.tools
            .iter()
            .find(|tool| tool.name == name)
            .map(|tool| &tool.definition)
    }

    pub fn command_execution_allowed(&self) -> bool {
        self.command_execution_allowed
    }

    pub fn subscribe_active_roots(&self) -> watch::Receiver<Vec<PathBuf>> {
        self.active_roots_tx.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn active_workspace_roots(&self) -> Vec<PathBuf> {
        self.active_roots.lock().clone()
    }

    pub fn tracked_workspace_roots(&self) -> Vec<PathBuf> {
        if self.track_workspace_engine {
            WorkspaceEngine::global().tracked_roots()
        } else {
            Vec::new()
        }
    }

    pub(crate) fn attach_ipc_roots_sync(&self, sync: Option<RootsSyncHook>) {
        *self.ipc_roots_sync.write() = sync;
    }

    pub fn sync_ipc_roots(&self) {
        let _gate = self.ipc_sync_gate.lock();
        let sync = self.ipc_roots_sync.read().clone();
        let Some(sync) = sync else {
            return;
        };
        let active = self.active_roots.lock().clone();
        let tracked = self.tracked_workspace_roots();
        sync(&active, &tracked);
    }

    pub(crate) fn record_active_root(&self, path: PathBuf) {
        {
            let seen = self.seen_active_inputs.lock();
            if seen.contains(&path) {
                return;
            }
        }
        let dir = if path.is_dir() {
            path.clone()
        } else if path.is_file()
            && let Some(parent) = path.parent().filter(|p| p.is_dir())
        {
            parent.to_path_buf()
        } else {
            return;
        };
        let canon = canonicalize_best_effort(&find_git_root(&dir).unwrap_or(dir));
        if !canon.is_dir() {
            return;
        }
        {
            let mut seen = self.seen_active_inputs.lock();
            if seen.len() >= MAX_ACTIVE_ROOTS * 4 {
                seen.clear();
            }
            seen.insert(path);
        }
        let mut roots = self.active_roots.lock();
        if roots
            .iter()
            .any(|existing| canonical_paths_eq(existing, &canon))
        {
            return;
        }
        if roots.len() >= MAX_ACTIVE_ROOTS {
            roots.remove(0);
        }
        roots.push(canon);
        let snapshot = roots.clone();
        drop(roots);
        self.active_roots_tx.send_replace(snapshot);
    }

    /// Seeds active workspace roots (e.g. restored across a hot-reload worker swap),
    /// validating existing directories, deduplicating case-insensitively on Windows,
    /// updating the `active_roots` watch channel, and immediately triggering `ipc_roots_sync`.
    pub fn seed_active_roots(&self, roots: &[PathBuf]) {
        let mut valid = Vec::with_capacity(roots.len());
        for path in roots {
            if !path.is_dir() {
                continue;
            }
            let canon = canonicalize_best_effort(path);
            if canon.is_dir() {
                valid.push(canon);
            }
        }
        if valid.is_empty() {
            return;
        }
        let snapshot = {
            let mut guard = self.active_roots.lock();
            let mut changed = false;
            for canon in valid {
                if guard
                    .iter()
                    .any(|existing| canonical_paths_eq(existing, &canon))
                {
                    continue;
                }
                if guard.len() >= MAX_ACTIVE_ROOTS {
                    guard.remove(0);
                }
                guard.push(canon);
                changed = true;
            }
            changed.then(|| guard.clone())
        };
        if let Some(snapshot) = snapshot {
            self.active_roots_tx.send_replace(snapshot);
        }
        self.sync_ipc_roots();
    }

    async fn run_with_budget(
        &self,
        tool: &RegisteredTool,
        args: Map<String, Value>,
        default_root: Option<PathBuf>,
        overrides: ToolCallOverrides,
    ) -> ToolOutput {
        // Give mutating `apply_edits` a small grace window beyond the production call budget so
        // post-timeout process-tree cleanup and `rollback_on_verify_fail` cannot be dropped mid-flight.
        const MUTATING_ROLLBACK_GRACE: Duration = Duration::from_secs(5);
        let base_budget = overrides
            .call_timeout_secs
            .map(Duration::from_secs)
            .unwrap_or(self.call_budget);
        let elapsed = overrides
            .entered_at
            .map_or(Duration::ZERO, |start| start.elapsed());
        if tool.name == "apply_edits" {
            let mut call = overrides;
            let cancel = call.cancel.get_or_insert_default().clone();
            let future = (tool.handler)(args, default_root, call);
            tokio::pin!(future);
            return tokio::select! {
                biased;
                output = &mut future => output,
                () = tokio::time::sleep(base_budget.saturating_sub(elapsed)) => {
                    cancel.cancel();
                    match timeout(MUTATING_ROLLBACK_GRACE, &mut future).await {
                        Ok(output) => output,
                        Err(_) => ToolOutput {
                            text: format!("Error: tool '{}' timed out after {} call budget (cleanup grace exceeded). [effects: unknown — inspect disk state before retrying]", tool.name, format_budget_label(base_budget)),
                            structured_content: Some(json!({"effects":"unknown","verify_status":"unknown"})),
                            is_error: true,
                        },
                    }
                }
            };
        }
        let mut call = overrides;
        let work_guard = RequestWorkGuard::new(call.cancel.as_ref());
        call.cancel = Some(work_guard.token());
        match timeout(
            base_budget.saturating_sub(elapsed),
            (tool.handler)(args, default_root, call),
        )
        .await
        {
            Ok(out) => out,
            Err(_) => ToolOutput::err(format!(
                "Error: tool '{}' timed out after {} call budget.",
                tool.name,
                format_budget_label(base_budget),
            )),
        }
    }

    async fn execute_registered_tool(
        &self,
        tool: &RegisteredTool,
        args: Map<String, Value>,
        default_root: Option<PathBuf>,
        overrides: ToolCallOverrides,
    ) -> ToolOutput {
        let candidate_roots =
            extract_candidate_roots_for_tool(&tool.name, &args, default_root.as_deref());
        let output = self
            .run_with_budget(tool, args, default_root, overrides)
            .await;
        if !output.is_error {
            for dir in candidate_roots {
                self.record_active_root(dir);
            }
        }
        self.sync_ipc_roots();
        output
    }

    pub async fn call(
        &self,
        name: &str,
        args: Map<String, Value>,
        cwd: Option<PathBuf>,
        mut overrides: ToolCallOverrides,
    ) -> Result<ToolOutput, IpcDispatchRejection> {
        overrides.mcp_response = true;
        let Some(tool) = self.tools.iter().find(|t| t.name == name) else {
            return Err(IpcDispatchRejection::ToolNotEnabled);
        };
        Ok(self
            .execute_registered_tool(tool, args, cwd, overrides)
            .await)
    }

    pub async fn call_ipc(
        &self,
        name: &str,
        args: Map<String, Value>,
        cwd: Option<PathBuf>,
        overrides: ToolCallOverrides,
    ) -> Result<ToolOutput, IpcDispatchRejection> {
        let Some(tool) = self.find_ipc_tool(name) else {
            return Err(IpcDispatchRejection::ToolNotEnabled);
        };
        Ok(self
            .execute_registered_tool(tool, args, cwd, overrides)
            .await)
    }
}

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
    tools_json_cache: OnceLock<(String, String)>,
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
            tools_json_cache: OnceLock::new(),
            modern_protocol: AtomicBool::new(false),
            roots_state: SyncMutex::new(RootsCache::default()),
            roots_fetch_lock: tokio::sync::Mutex::new(()),
            roots_tx,
            roots_timeout: Duration::from_millis(1000),
        }
    }

    pub fn with_workspace_root_sync(mut self, enabled: bool) -> Self {
        Arc::get_mut(&mut self.code)
            .expect("server has not been shared")
            .track_workspace_engine = enabled;
        self
    }

    fn tools_json_pair(&self) -> &(String, String) {
        self.tools_json_cache.get_or_init(|| {
            let defs: Vec<&Value> = self.code.tools.iter().map(|t| &t.definition).collect();
            let legacy = json!({ "tools": defs }).to_string();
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
        self.code
            .tools
            .iter()
            .map(|t| t.definition.clone())
            .collect()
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

    fn report_cancelled_tool(&self, name: &str) -> bool {
        matches!(name, "apply_edits" | "checkpoint")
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
            if !ctx.modern_2026
                && (should_request_roots_for_args(&args)
                    || matches!(name.as_str(), "apply_edits" | "checkpoint"))
            {
                self.ensure_roots_if_needed(&ctx.peer, ctx.cancel.clone())
                    .await;
            }
            let default_root = self.default_workspace_root();
            let client_workspace_roots = if matches!(name.as_str(), "apply_edits" | "checkpoint") {
                self.client_workspace_roots()
            } else {
                Vec::new()
            };
            let overrides = ToolCallOverrides {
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
            tool_result(out)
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

pub fn tool_result_bounded(out: ToolOutput, max_wire_bytes: usize) -> Value {
    let out = clamp_tool_output_to_wire_bytes(out, max_wire_bytes);
    let mut value = json!({
        "content": [{ "type": "text", "text": out.text }],
        "isError": out.is_error,
    });
    if let Some(content) = out.structured_content {
        value["structuredContent"] = content;
    }
    value
}

pub fn tool_result(out: ToolOutput) -> Value {
    tool_result_bounded(out, resolve_inline_max_bytes(None))
}

pub fn parse_tool_arguments_owned(name: &str, raw: Value) -> Result<Map<String, Value>, String> {
    match raw {
        Value::Null => Ok(Map::new()),
        Value::Object(map) => Ok(map),
        other => parse_tool_arguments(name, Some(&other)),
    }
}

pub fn parse_tool_arguments(name: &str, raw: Option<&Value>) -> Result<Map<String, Value>, String> {
    match raw {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(Value::String(s)) if s.trim_start().starts_with('{') => {
            match serde_json::from_str::<Value>(s) {
                Ok(Value::Object(map)) => Ok(map),
                Ok(_) => Err(format!(
                    "Invalid params: 'arguments' for '{name}' must be a JSON object"
                )),
                Err(_) => Err(format!(
                    "Invalid params: malformed JSON string in 'arguments' for '{name}'"
                )),
            }
        }
        Some(other) => {
            let kind = if other.is_array() {
                "array"
            } else if other.is_boolean() {
                "boolean"
            } else if other.is_number() {
                "number"
            } else {
                "string"
            };
            Err(format!(
                "Invalid params: 'arguments' for '{name}' must be an object (received {kind})"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn exchange_ndjson(server: Arc<McpServer>, requests: &[Value]) -> Vec<Value> {
        let mut wire = String::new();
        for req in requests {
            wire.push_str(&req.to_string());
            wire.push('\n');
        }
        let (mut out_reader, out_writer) = tokio::io::duplex(64 * 1024);
        let serve_task = tokio::spawn(async move {
            serve_stdio(server, Cursor::new(wire.into_bytes()), out_writer).await;
        });
        let mut raw = Vec::new();
        out_reader.read_to_end(&mut raw).await.expect("read output");
        serve_task.await.expect("serve_stdio finished");
        String::from_utf8(raw)
            .expect("utf8 output")
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json frame"))
            .collect()
    }

    fn reply_by_id(frames: &[Value], id: i64) -> &Value {
        frames
            .iter()
            .find(|f| f.get("id") == Some(&json!(id)))
            .unwrap_or_else(|| panic!("missing response for id {id} in {frames:?}"))
    }

    #[tokio::test]
    async fn initialize_negotiates_version_and_tracks_roots_lifecycle() {
        let echo_tool = RegisteredTool {
            name: "echo_root".to_string(),
            definition: json!({ "name": "echo_root", "inputSchema": { "type": "object" } }),
            handler: Arc::new(|_args, root, _overrides| {
                Box::pin(async move {
                    ToolOutput::ok(
                        root.map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "none".to_string()),
                    )
                })
            }),
        };
        let server = Arc::new(McpServer::new(vec![echo_tool]));
        let frames = exchange_ndjson(
            Arc::clone(&server),
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": { "roots": { "listChanged": true } }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "initialize",
                    "params": { "protocolVersion": "1999-01-01", "capabilities": { "roots": {} } }
                }),
            ],
        )
        .await;
        assert_eq!(
            reply_by_id(&frames, 1)["result"]["protocolVersion"],
            "2025-11-25"
        );
        assert_eq!(
            reply_by_id(&frames, 2)["result"]["protocolVersion"],
            DEFAULT_PROTOCOL_VERSION
        );

        // Live bidirectional roots update + empty-roots clearing over duplex streams.
        let dir = std::env::temp_dir().join(format!("agyrs-mcp-proto-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let uri = format!(
            "file:///{}",
            dir.to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
        );

        let (mut in_writer, in_reader) = tokio::io::duplex(16 * 1024);
        let (out_reader, out_writer) = tokio::io::duplex(16 * 1024);
        let srv = Arc::clone(&server);
        let serve_task = tokio::spawn(async move {
            serve_stdio(srv, in_reader, out_writer).await;
        });

        let mut reader = BufReader::new(out_reader);
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();

        in_writer
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{\"roots\":{\"listChanged\":true}}}}\n\
                  {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"echo_root\",\"arguments\":{}}}\n",
            )
            .await
            .expect("write init + call");

        // Read initialize response + server->client roots/list request.
        let mut responded_roots = false;
        let mut call_reply: Option<Value> = None;
        for _ in 0..5 {
            line.clear();
            reader.read_line(&mut line).await.expect("read line");
            let v: Value = serde_json::from_str(&line).expect("json");
            if v.get("method").and_then(Value::as_str) == Some("roots/list") {
                let req_id = v["id"].clone();
                let resp = format!(
                    "{}\n",
                    json!({"jsonrpc":"2.0","id":req_id,"result":{"roots":[{"uri":uri}]}})
                );
                in_writer
                    .write_all(resp.as_bytes())
                    .await
                    .expect("write roots");
                responded_roots = true;
            } else if v.get("id") == Some(&json!(2)) {
                call_reply = Some(v);
                break;
            }
        }
        assert!(responded_roots);
        assert_eq!(
            server.default_workspace_root().as_deref(),
            Some(dir.as_path())
        );
        assert_eq!(
            call_reply.expect("call 2")["result"]["content"][0]["text"],
            dir.to_string_lossy().as_ref()
        );

        // Notify roots changed -> server re-fetches and empty roots clears default_root.
        in_writer
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/roots/list_changed\"}\n\
                  {\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"echo_root\",\"arguments\":{}}}\n",
            )
            .await
            .expect("write roots_changed + call 3");
        for _ in 0..5 {
            line.clear();
            reader.read_line(&mut line).await.expect("read line");
            let v: Value = serde_json::from_str(&line).expect("json");
            if v.get("method").and_then(Value::as_str) == Some("roots/list") {
                let req_id = v["id"].clone();
                let resp = format!(
                    "{}\n",
                    json!({"jsonrpc":"2.0","id":req_id,"result":{"roots":[]}})
                );
                in_writer
                    .write_all(resp.as_bytes())
                    .await
                    .expect("write empty roots");
            } else if v.get("id") == Some(&json!(3)) {
                assert_eq!(v["result"]["content"][0]["text"], "none");
                break;
            }
        }
        assert_eq!(server.default_workspace_root(), None);

        drop(in_writer);
        serve_task.await.expect("serve_stdio exit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn validates_tool_arguments_and_unknown_methods() {
        assert!(parse_tool_arguments("t", None).expect("none").is_empty());
        assert!(
            parse_tool_arguments("t", Some(&json!("{\"a\":1}")))
                .expect("json string")
                .contains_key("a")
        );
        assert!(parse_tool_arguments("t", Some(&json!([1, 2]))).is_err());
        assert!(parse_tool_arguments("t", Some(&json!("{bad"))).is_err());

        let server = Arc::new(McpServer::new(Vec::new()));
        let frames = exchange_ndjson(
            server,
            &[
                json!({"jsonrpc": "2.0", "id": 5, "method": "nope"}),
                json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "ghost"}}),
            ],
        )
        .await;
        assert_eq!(reply_by_id(&frames, 5)["error"]["code"], -32601);
        assert_eq!(reply_by_id(&frames, 6)["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn tools_call_enforces_call_budget_timeout_and_keeps_serving() {
        use std::time::Instant;

        let default_server = McpServer::new(Vec::new());
        assert_eq!(
            default_server.code.call_budget,
            Duration::from_secs(MCP_CALL_BUDGET_SEC)
        );

        let slow_tool = RegisteredTool {
            name: "slow_tool".to_string(),
            definition: json!({ "name": "slow_tool", "inputSchema": { "type": "object" } }),
            handler: Arc::new(|_args, _root, _overrides| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    ToolOutput::ok("too-late")
                })
            }),
        };
        let fast_tool = RegisteredTool {
            name: "fast_tool".to_string(),
            definition: json!({ "name": "fast_tool", "inputSchema": { "type": "object" } }),
            handler: Arc::new(|_args, _root, _overrides| {
                Box::pin(async { ToolOutput::ok("fast-ok") })
            }),
        };
        let server = Arc::new(
            McpServer::new(vec![slow_tool, fast_tool]).with_call_budget(Duration::from_millis(80)),
        );

        let started = Instant::now();
        let frames = exchange_ndjson(
            Arc::clone(&server),
            &[
                json!({"jsonrpc":"2.0","id":21,"method":"tools/call","params":{"name":"slow_tool","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":22,"method":"tools/list"}),
                json!({"jsonrpc":"2.0","id":23,"method":"tools/call","params":{"name":"fast_tool","arguments":{}}}),
            ],
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "slow tool must time out promptly"
        );
        assert_eq!(frames.len(), 3, "expected 3 responses, got: {frames:?}");
        let f_slow = reply_by_id(&frames, 21);
        assert!(f_slow.get("error").is_none(), "got: {f_slow}");
        assert_eq!(f_slow["result"]["isError"], json!(true));
        let timeout_text = f_slow["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(
            timeout_text.contains("slow_tool")
                && timeout_text.contains("timed out")
                && timeout_text.contains("80ms"),
            "unexpected timeout message: {timeout_text}"
        );
        assert_eq!(
            reply_by_id(&frames, 22)["result"]["tools"]
                .as_array()
                .expect("tools")
                .len(),
            2
        );
        let f_fast = reply_by_id(&frames, 23);
        assert_eq!(f_fast["result"]["isError"], json!(false));
        assert_eq!(f_fast["result"]["content"][0]["text"], json!("fast-ok"));
    }

    #[tokio::test]
    async fn supports_mcp_2026_07_28_discover_stateless_meta_caching_and_no_roots() {
        let ws = std::env::temp_dir().join(format!("agyrs-mcp-2026-{}", std::process::id()));
        std::fs::create_dir_all(&ws).expect("mkdir");
        std::fs::write(ws.join("README.md"), "# 2026 Test\n").expect("write readme");

        let echo_tool = RegisteredTool {
            name: "echo_root".to_string(),
            definition: json!({ "name": "echo_root", "inputSchema": { "type": "object" } }),
            handler: Arc::new(|_args, root, _overrides| {
                Box::pin(async move {
                    ToolOutput::ok(
                        root.map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "none".to_string()),
                    )
                })
            }),
        };
        let server = Arc::new(McpServer::new(vec![echo_tool]).with_default_root(Some(ws.clone())));

        let frames = exchange_ndjson(
            server,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "server/discover",
                    "params": {
                        "_meta": {
                            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                            "io.modelcontextprotocol/clientInfo": { "name": "test-2026", "version": "1.0" }
                        }
                    }
                }),
                json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
                json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": { "uri": "skill://agyrs-cli/SKILL.md" } }),
                json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/read", "params": { "uri": "agyrs://snapshot" } }),
                json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "echo_root", "arguments": {} } }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": "tools/list",
                    "params": { "_meta": { "io.modelcontextprotocol/protocolVersion": "2099-01-01" } }
                }),
            ],
        )
        .await;

        assert!(
            frames
                .iter()
                .all(|f| f.get("method").and_then(Value::as_str) != Some("roots/list")),
            "2026-07-28 stdio mode must never emit server->client requests: {frames:?}"
        );

        let disc = reply_by_id(&frames, 1);
        assert_eq!(disc["result"]["resultType"], "complete");
        assert_eq!(disc["result"]["supportedVersions"], json!(["2026-07-28"]));
        assert_eq!(
            disc["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            SERVER_NAME
        );
        assert_eq!(disc["result"]["ttlMs"], json!(DEFAULT_CACHE_TTL_MS));
        assert_eq!(disc["result"]["cacheScope"], "public");

        let tools_resp = reply_by_id(&frames, 2);
        assert_eq!(tools_resp["result"]["resultType"], "complete");
        assert_eq!(tools_resp["result"]["ttlMs"], json!(DEFAULT_CACHE_TTL_MS));
        assert_eq!(tools_resp["result"]["cacheScope"], "public");

        for retired_resource in [3, 4] {
            assert_eq!(
                reply_by_id(&frames, retired_resource)["error"]["code"],
                -32002
            );
        }

        let call_resp = reply_by_id(&frames, 5);
        assert_eq!(call_resp["result"]["resultType"], "complete");
        assert_eq!(
            call_resp["result"]["content"][0]["text"],
            ws.to_string_lossy().as_ref()
        );

        let unsup = reply_by_id(&frames, 6);
        assert_eq!(
            unsup["error"]["code"],
            json!(UNSUPPORTED_PROTOCOL_VERSION_CODE)
        );
        assert_eq!(unsup["error"]["data"]["requested"], "2099-01-01");
        assert!(
            unsup["error"]["data"]["supported"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| v == "2026-07-28"))
        );

        // Stateless 2026 call without prior server/discover works directly via _meta.
        let fresh = Arc::new(McpServer::new(Vec::new()));
        let stateless = exchange_ndjson(
            fresh,
            &[json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "ping",
                "params": { "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } }
            })],
        )
        .await;
        assert_eq!(
            reply_by_id(&stateless, 7)["result"],
            json!({ "resultType": "complete" })
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn isolates_tool_panic_and_keeps_serving_subsequent_requests() {
        let panicking_tool = RegisteredTool {
            name: "boom".to_string(),
            definition: json!({ "name": "boom", "inputSchema": { "type": "object" } }),
            handler: Arc::new(|_args, _root, _overrides| {
                Box::pin(async {
                    panic!("simulated tool panic");
                })
            }),
        };
        let server = Arc::new(McpServer::new(vec![panicking_tool]));
        let frames = exchange_ndjson(
            server,
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"boom","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
            ],
        )
        .await;
        assert_eq!(frames.len(), 2);
        assert_eq!(reply_by_id(&frames, 1)["error"]["code"], json!(-32603));
        assert_eq!(reply_by_id(&frames, 2)["result"], json!({}));
    }

    #[tokio::test]
    async fn pipelined_initialize_completes_before_following_tool_call() {
        let echo_tool = RegisteredTool {
            name: "echo_root".to_string(),
            definition: json!({ "name": "echo_root", "inputSchema": { "type": "object" } }),
            handler: Arc::new(|_args, root, _overrides| {
                Box::pin(async move {
                    ToolOutput::ok(
                        root.map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "none".to_string()),
                    )
                })
            }),
        };
        let server = Arc::new(McpServer::new(vec![echo_tool]));
        let (mut in_writer, in_reader) = tokio::io::duplex(8192);
        let (mut out_reader, out_writer) = tokio::io::duplex(8192);

        let srv = Arc::clone(&server);
        let serve_task = tokio::spawn(async move {
            serve_stdio(srv, in_reader, out_writer).await;
        });

        let pipelined = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{"roots":{}}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo_root","arguments":{}}}"#,
            "\n"
        );
        in_writer
            .write_all(pipelined.as_bytes())
            .await
            .expect("write");

        let mut collected = String::new();
        let mut buf = [0u8; 2048];
        let mut saw_roots_req = false;
        for _ in 0..10 {
            let n = tokio::time::timeout(Duration::from_secs(2), out_reader.read(&mut buf))
                .await
                .expect("timeout")
                .expect("read");
            if n == 0 {
                break;
            }
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
            for line in collected.lines() {
                if let Ok(v) = serde_json::from_str::<Value>(line)
                    && v.get("method").and_then(Value::as_str) == Some("roots/list")
                {
                    let req_id = v["id"].clone();
                    let dir = std::env::temp_dir();
                    let uri = format!(
                        "file:///{}",
                        dir.to_string_lossy()
                            .replace('\\', "/")
                            .trim_start_matches('/')
                    );
                    let resp = format!(
                        "{}\n",
                        json!({"jsonrpc": "2.0", "id": req_id, "result": {"roots": [{"uri": uri}]}})
                    );
                    in_writer
                        .write_all(resp.as_bytes())
                        .await
                        .expect("write roots resp");
                    saw_roots_req = true;
                    break;
                }
            }
            if saw_roots_req {
                break;
            }
        }
        assert!(
            saw_roots_req,
            "expected roots/list request, got: {collected}"
        );
        drop(in_writer);
        let mut rest = Vec::new();
        out_reader.read_to_end(&mut rest).await.expect("read rest");
        collected.push_str(&String::from_utf8_lossy(&rest));
        serve_task.await.expect("serve_stdio");

        let tool_resp = collected
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v.get("id") == Some(&json!(2)))
            .expect("tool response");
        let text = tool_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert_ne!(
            text, "none",
            "pipelined tools/call should have observed roots from initialize"
        );
    }

    #[tokio::test]
    async fn ndjson_skips_whitespace_only_lines_without_stalling_buffered_frames() {
        let server = Arc::new(McpServer::new(Vec::new()));
        let input = concat!(
            "\n\r\n   \n",
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            "\n   \t \r\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            "\n"
        );
        let (mut out_reader, out_writer) = tokio::io::duplex(4096);
        serve_stdio(server, Cursor::new(input.as_bytes().to_vec()), out_writer).await;
        let mut out = Vec::new();
        out_reader.read_to_end(&mut out).await.expect("read output");
        let frames: Vec<Value> = String::from_utf8(out)
            .expect("utf8")
            .lines()
            .map(|l| serde_json::from_str(l).expect("json"))
            .collect();
        assert_eq!(
            frames.len(),
            2,
            "expected 2 ping responses, got: {frames:?}"
        );
        assert!(frames.iter().any(|f| f["id"] == json!(1)));
        assert!(frames.iter().any(|f| f["id"] == json!(2)));
    }

    #[tokio::test]
    async fn windows_apply_edits_timeout_enforces_bounded_cleanup_grace() {
        let tools = CodeTools::new(
            vec![RegisteredTool {
                name: "apply_edits".to_string(),
                definition: json!({"name": "apply_edits"}),
                handler: Arc::new(|_, _, _| Box::pin(std::future::pending::<ToolOutput>())),
            }],
            true,
        );
        let output = tools
            .call(
                "apply_edits",
                Map::new(),
                None,
                ToolCallOverrides {
                    call_timeout_secs: Some(0),
                    ..Default::default()
                },
            )
            .await
            .expect("apply_edits registered");
        assert!(output.is_error);
        assert_eq!(
            output.structured_content,
            Some(json!({"effects":"unknown","verify_status":"unknown"}))
        );
        assert!(
            output.text.contains("timed out") && output.text.contains("cleanup grace exceeded"),
            "unexpected timeout output: {}",
            output.text
        );
    }

    #[tokio::test]
    async fn cancelled_apply_edits_still_emits_response_and_forwards_overrides() {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let saw_entered_at = Arc::new(AtomicBool::new(false));
        let started_c = Arc::clone(&started);
        let release_c = Arc::clone(&release);
        let saw_entered_at_c = Arc::clone(&saw_entered_at);

        let apply_tool = RegisteredTool {
            name: "apply_edits".to_string(),
            definition: json!({"name": "apply_edits"}),
            handler: Arc::new(move |_args, _root, overrides| {
                let started = Arc::clone(&started_c);
                let release = Arc::clone(&release_c);
                let saw_entered_at = Arc::clone(&saw_entered_at_c);
                Box::pin(async move {
                    saw_entered_at.store(overrides.entered_at.is_some(), Ordering::Release);
                    started.notify_one();
                    release.notified().await;
                    ToolOutput::ok("applied [effects: applied]")
                })
            }),
        };
        let server = Arc::new(McpServer::new(vec![apply_tool]));
        let (mut in_writer, in_reader) = tokio::io::duplex(8192);
        let (mut out_reader, out_writer) = tokio::io::duplex(8192);

        let srv = Arc::clone(&server);
        let serve_task = tokio::spawn(async move {
            serve_stdio(srv, in_reader, out_writer).await;
        });

        let call = concat!(
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"apply_edits","arguments":{"cwd":"/tmp"}}}"#,
            "\n"
        );
        in_writer.write_all(call.as_bytes()).await.expect("write");
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("handler started");

        let cancel = concat!(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":10}}"#,
            "\n"
        );
        in_writer
            .write_all(cancel.as_bytes())
            .await
            .expect("write cancel");
        tokio::time::sleep(Duration::from_millis(30)).await;
        release.notify_one();

        let mut buf = [0u8; 2048];
        let mut collected = String::new();
        while !collected.contains("[effects: applied]") {
            let n = tokio::time::timeout(Duration::from_secs(2), out_reader.read(&mut buf))
                .await
                .expect("expected apply_edits response even after cancellation")
                .expect("read");
            assert!(n > 0, "unexpected EOF before response: {collected}");
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
        }

        drop(in_writer);
        serve_task.await.expect("serve_stdio");
        assert!(
            saw_entered_at.load(Ordering::Acquire),
            "expected entered_at override to be forwarded"
        );
    }

    #[tokio::test]
    async fn cancelled_roots_fetch_preserves_dirty_flag_for_next_request() {
        let echo_tool = RegisteredTool {
            name: "echo_root".to_string(),
            definition: json!({"name": "echo_root"}),
            handler: Arc::new(|_args, root, _overrides| {
                Box::pin(async move {
                    ToolOutput::ok(
                        root.map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "none".to_string()),
                    )
                })
            }),
        };
        let server = Arc::new(McpServer::new(vec![echo_tool]));
        let (mut in_writer, in_reader) = tokio::io::duplex(8192);
        let (mut out_reader, out_writer) = tokio::io::duplex(8192);

        let srv = Arc::clone(&server);
        let serve_task = tokio::spawn(async move {
            serve_stdio(srv, in_reader, out_writer).await;
        });

        let init_and_first = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{"roots":{}}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo_root","arguments":{}}}"#,
            "\n"
        );
        in_writer
            .write_all(init_and_first.as_bytes())
            .await
            .expect("write");

        let mut buf = [0u8; 2048];
        let mut collected = String::new();
        let mut first_roots_id: Option<Value> = None;
        while first_roots_id.is_none() {
            let n = tokio::time::timeout(Duration::from_secs(2), out_reader.read(&mut buf))
                .await
                .expect("wait first roots/list")
                .expect("read");
            assert!(n > 0);
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
            first_roots_id = collected
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .find(|v| v.get("method").and_then(Value::as_str) == Some("roots/list"))
                .and_then(|v| v.get("id").cloned());
        }

        // Cancel request #2 while roots/list is still pending, then send request #3.
        let cancel_and_second = concat!(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo_root","arguments":{}}}"#,
            "\n"
        );
        in_writer
            .write_all(cancel_and_second.as_bytes())
            .await
            .expect("write cancel and second call");

        let mut second_roots_id: Option<Value> = None;
        while second_roots_id.is_none() {
            let n = tokio::time::timeout(Duration::from_secs(2), out_reader.read(&mut buf))
                .await
                .expect("expected second roots/list after cancelled first fetch")
                .expect("read");
            assert!(n > 0);
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
            second_roots_id = collected
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .filter(|v| v.get("method").and_then(Value::as_str) == Some("roots/list"))
                .filter_map(|v| v.get("id").cloned())
                .find(|id| Some(id) != first_roots_id.as_ref());
        }

        let dir = std::env::temp_dir();
        let uri = format!(
            "file:///{}",
            dir.to_string_lossy()
                .replace('\\', "/")
                .trim_start_matches('/')
        );
        let resp = format!(
            "{}\n",
            json!({"jsonrpc": "2.0", "id": second_roots_id, "result": {"roots": [{"uri": uri}]}})
        );
        in_writer
            .write_all(resp.as_bytes())
            .await
            .expect("write second roots response");

        while !collected.lines().any(|l| {
            serde_json::from_str::<Value>(l)
                .ok()
                .is_some_and(|v| v.get("id") == Some(&json!(3)))
        }) {
            let n = tokio::time::timeout(Duration::from_secs(2), out_reader.read(&mut buf))
                .await
                .expect("wait request #3 response")
                .expect("read");
            assert!(n > 0);
            collected.push_str(&String::from_utf8_lossy(&buf[..n]));
        }

        drop(in_writer);
        serve_task.await.expect("serve_stdio");

        let third_resp = collected
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v.get("id") == Some(&json!(3)))
            .expect("response for id=3");
        let text = third_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert_ne!(
            text, "none",
            "second request should resolve default_root after first fetch was cancelled"
        );
    }

    #[test]
    fn tool_result_enforces_json_rpc_wire_byte_cap_under_dense_escaping() {
        // Dense quotes, backslashes, and newlines double wire size under JSON encoding.
        let dense = "\"\\\"\n".repeat(2_400);
        assert!(dense.len() < 9_800, "raw text is below 9800 B");
        let val = tool_result_bounded(ToolOutput::ok(dense), 9_800);
        let full_rpc = json!({
            "jsonrpc": "2.0",
            "id": 9999,
            "result": val,
        })
        .to_string();
        assert!(
            full_rpc.len() <= 9_800,
            "JSON-RPC wire line exceeded 9800 B: got {} B",
            full_rpc.len()
        );
        let text = val["content"][0]["text"].as_str().expect("text");
        assert!(
            text.contains("[truncated for wire budget]"),
            "expected wire truncation marker"
        );

        // Normal payloads stay untouched without cloning or markers.
        let normal = tool_result_bounded(ToolOutput::ok("plain result"), 9_800);
        assert_eq!(normal["content"][0]["text"], "plain result");
    }

    #[tokio::test]
    async fn locked_default_root_never_requests_roots_list_or_overrides_workspace() {
        let locked_ws =
            std::env::temp_dir().join(format!("agyrs-mcp-locked-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&locked_ws);
        std::fs::create_dir_all(&locked_ws).expect("mkdir locked_ws");

        let echo_tool = RegisteredTool {
            name: "echo_root".to_string(),
            definition: json!({ "name": "echo_root", "inputSchema": { "type": "object" } }),
            handler: Arc::new(|_args, root, _overrides| {
                Box::pin(async move {
                    ToolOutput::ok(
                        root.map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "none".to_string()),
                    )
                })
            }),
        };
        let apply_tool = RegisteredTool {
            name: "apply_edits".to_string(),
            definition: json!({ "name": "apply_edits", "inputSchema": { "type": "object" } }),
            handler: Arc::new(|_args, root, overrides| {
                Box::pin(async move {
                    let root_str = root
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "none".to_string());
                    let roots_joined = overrides
                        .client_workspace_roots
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("|");
                    ToolOutput::ok(format!("{root_str}::{roots_joined}"))
                })
            }),
        };

        let server = Arc::new(
            McpServer::new(vec![echo_tool, apply_tool]).with_default_root(Some(locked_ws.clone())),
        );
        let frames = exchange_ndjson(
            Arc::clone(&server),
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": { "roots": { "listChanged": true } }
                    }
                }),
                json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": { "name": "echo_root", "arguments": {} }
                }),
                json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": { "name": "apply_edits", "arguments": {} }
                }),
            ],
        )
        .await;

        assert!(
            frames
                .iter()
                .all(|f| f.get("method").and_then(Value::as_str) != Some("roots/list")),
            "explicit --workspace root must never emit roots/list: {frames:?}"
        );
        let expected_ws = locked_ws.to_string_lossy().into_owned();
        assert_eq!(
            server.default_workspace_root().as_deref(),
            Some(locked_ws.as_path())
        );
        assert_eq!(server.client_workspace_roots(), vec![locked_ws.clone()]);
        assert_eq!(
            reply_by_id(&frames, 2)["result"]["content"][0]["text"],
            expected_ws
        );
        assert_eq!(
            reply_by_id(&frames, 3)["result"]["content"][0]["text"],
            format!("{expected_ws}::{expected_ws}")
        );

        let _ = std::fs::remove_dir_all(&locked_ws);
    }

    #[test]
    fn request_work_guard_cancels_child_on_drop_and_parent_cancel() {
        let parent = CancellationToken::new();
        let child = {
            let guard = RequestWorkGuard::new(Some(&parent));
            let tok = guard.token();
            assert!(!tok.is_cancelled());
            tok
        };
        assert!(
            child.is_cancelled(),
            "dropping RequestWorkGuard must cancel child token"
        );
        assert!(
            !parent.is_cancelled(),
            "dropping RequestWorkGuard must not cancel parent token"
        );

        let guard2 = RequestWorkGuard::new(Some(&parent));
        let child2 = guard2.token();
        parent.cancel();
        assert!(
            child2.is_cancelled(),
            "cancelling parent token must propagate to RequestWorkGuard child"
        );
    }

    #[test]
    fn seed_active_roots_validates_dedups_and_triggers_ipc_sync() {
        let base =
            std::env::temp_dir().join(format!("agyrs-seed-active-roots-{}", std::process::id()));
        let dir_a = base.join("repo-a");
        let dir_b = base.join("repo-b");
        let missing = base.join("does-not-exist");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&dir_a).expect("mkdir a");
        std::fs::create_dir_all(&dir_b).expect("mkdir b");

        let tools = CodeTools::new(Vec::new(), true);
        let synced: Arc<SyncMutex<Vec<Vec<PathBuf>>>> = Arc::new(SyncMutex::new(Vec::new()));
        let synced_hook = Arc::clone(&synced);
        tools.attach_ipc_roots_sync(Some(Arc::new(move |active, _tracked| {
            synced_hook.lock().push(active.to_vec());
        })));

        let rx = tools.subscribe_active_roots();
        tools.seed_active_roots(&[dir_a.clone(), missing, dir_a.clone(), dir_b.clone()]);

        let expected_a = canonicalize_best_effort(&dir_a);
        let expected_b = canonicalize_best_effort(&dir_b);
        assert_eq!(*rx.borrow(), vec![expected_a.clone(), expected_b.clone()]);
        let sync_log = synced.lock().clone();
        assert_eq!(sync_log.len(), 1);
        assert_eq!(sync_log[0], vec![expected_a, expected_b]);

        let _ = std::fs::remove_dir_all(&base);
    }
}
