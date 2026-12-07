//! Production stdio MCP server entry point with signal handling and bounded graceful shutdown.

use crate::mcp::server::{McpSession, McpSessionConfig};
use crate::shared::PACKAGE_NAME;
use crate::shared::tools::ToolFilter;
use agyrs_core::mcp_proto::create_peer;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::BufReader;

const SHUTDOWN_TIMEOUT_MS: u64 = 15_000;

/// Run the MCP server over process `stdin` / `stdout` with the default seven-tool surface.
pub async fn run_stdio_server() -> io::Result<()> {
    run_stdio_server_with_options(ToolFilter::default(), None).await
}

/// Run the MCP server over process `stdin` / `stdout` with an explicit [`ToolFilter`]
/// (`--tools` / `--eager-tools` / `--read-only`) until EOF, broken pipe, or OS exit signal.
pub async fn run_stdio_server_with_filter(tool_filter: ToolFilter) -> io::Result<()> {
    run_stdio_server_with_options(tool_filter, None).await
}

/// Run the MCP server over process `stdin` / `stdout` with an explicit [`ToolFilter`] and
/// optional static `--workspace` directory until EOF, broken pipe, or OS exit signal.
///
/// Diagnostics go to `stderr` to keep the negotiated JSON-RPC framing intact on `stdout`.
pub async fn run_stdio_server_with_options(
    tool_filter: ToolFilter,
    default_workspace: Option<PathBuf>,
) -> io::Result<()> {
    let (peer, driver) = create_peer();
    let session = McpSession::with_config(
        peer.clone(),
        McpSessionConfig {
            tool_filter,
            default_workspace,
            ..McpSessionConfig::default()
        },
    );

    let signal_peer = peer.clone();
    let signal_task = tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        signal_peer.shutdown();
    });

    eprintln!("[{PACKAGE_NAME}] listening on stdio; run doctor for bash diagnostics");

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    let run_res = driver.run(stdin, stdout, Arc::clone(&session)).await;

    signal_task.abort();

    let close_timeout = Duration::from_millis(SHUTDOWN_TIMEOUT_MS);
    if tokio::time::timeout(close_timeout, session.close())
        .await
        .is_err()
    {
        eprintln!(
            "[{PACKAGE_NAME}] shutdown timed out after {SHUTDOWN_TIMEOUT_MS}ms; exiting cleanly"
        );
    }

    run_res
}
