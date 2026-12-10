//! Tier 6 MCP stdio JSON-RPC 2.0 protocol server, seven-tool strict schemas, workspace
//! `roots/list` resolver, rate-limited progress heartbeats, and `agyrs-edit-shell-guide` prompt.

mod progress;
mod resources;
mod responses;
mod schemas;
mod server;
mod stdio;
mod workspace;
mod workspace_roots;
mod workspace_select;

#[cfg(test)]
pub(crate) use agyrs_core::mcp_proto::PROTOCOL_VERSION_2026;
pub use agyrs_core::mcp_proto::{
    JSONRPC_RESOURCE_NOT_FOUND, McpHandler, PeerHandle, RequestContext, RpcError, create_peer,
};
pub use resources::sha256_hex;
pub use schemas::{tool_definitions, tool_definitions_for};
pub use server::{McpSession, McpSessionConfig};
pub use stdio::{run_stdio_server, run_stdio_server_with_options};
