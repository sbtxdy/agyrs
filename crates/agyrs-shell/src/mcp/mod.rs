//! Tier 6 MCP session adapter, seven-tool strict schemas, workspace
//! `roots/list` resolver, and rate-limited progress heartbeats.

mod progress;
mod responses;
mod schemas;
mod server;
mod workspace;
mod workspace_roots;
mod workspace_select;

#[cfg(test)]
pub(crate) use agyrs_core::mcp_proto::PROTOCOL_VERSION_2026;
pub use agyrs_core::mcp_proto::{
    JSONRPC_RESOURCE_NOT_FOUND, McpHandler, PeerHandle, RequestContext, RpcError, create_peer,
};
pub use schemas::{tool_definitions, tool_definitions_for};
pub use server::{McpSession, McpSessionConfig};
