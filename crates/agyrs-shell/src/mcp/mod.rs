//! Tier 6 MCP stdio JSON-RPC 2.0 protocol server, seven-tool strict schemas, workspace
//! `roots/list` resolver, rate-limited progress heartbeats, and `agyrs-shell-guide` prompt.

mod progress;
mod resources;
mod responses;
mod schemas;
mod server;
mod stdio;
mod workspace;
mod workspace_roots;

pub use agyrs_core::mcp_proto::{
    ALL_SUPPORTED_PROTOCOL_VERSIONS, DEFAULT_CACHE_TTL_MS, DEFAULT_PROTOCOL_VERSION,
    JSONRPC_RESOURCE_NOT_FOUND, JSONRPC_UNSUPPORTED_PROTOCOL_VERSION, McpHandler, NotificationSink,
    PROTOCOL_VERSION_2026, PeerDriver, PeerHandle, RequestContext, RequestIdKey, RpcClientError,
    RpcError, SUPPORTED_PROTOCOL_VERSIONS, create_peer,
};
pub use progress::McpHeartbeat;
pub use resources::sha256_hex;
pub use responses::{compact_text_budget, tool_error_json, tool_invalid_params, tool_ok_json};
pub use schemas::{tool_definition_by_name, tool_definitions, tool_definitions_for};
pub use server::{McpSession, McpSessionConfig};
pub use stdio::{run_stdio_server, run_stdio_server_with_filter, run_stdio_server_with_options};
pub use workspace::{McpWorkspaceResolver, RootsFetcher, RootsFetcherFuture, file_uri_to_path};
