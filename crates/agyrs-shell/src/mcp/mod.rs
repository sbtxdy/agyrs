//! Tier 6 MCP session adapter, strict tool schemas, workspace
//! `roots/list` resolver, and rate-limited progress heartbeats.

mod job_pages;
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
#[cfg(test)]
pub(crate) use responses::is_tool_level_error_payload;
pub use schemas::{tool_definitions, tool_definitions_for};
pub use server::{McpSession, McpSessionConfig};
