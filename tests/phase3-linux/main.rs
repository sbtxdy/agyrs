//! Temporary agyrs-mcp binary. Expose only the four probe operations.
use agyrs_mcp::protocol::{McpServer, serve_stdio};
use agyrs_mcp::tools::register_tools_with_mode;
use std::sync::Arc;

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("mcp")
            if args.len() == 6
                && args[1] == "--workspace"
                && args[3..] == ["--profile", "code", "--read-only"] =>
        {
            let names = ["batch_search", "quick_outline", "read_slices", "analyze"]
                .into_iter()
                .map(String::from)
                .collect();
            let tools = register_tools_with_mode(Some(&names), true, None);
            let server = McpServer::new(tools).with_default_root(Some(args[2].clone().into()));
            agyrs_mcp::build_mcp_runtime().block_on(async {
                serve_stdio(Arc::new(server), tokio::io::stdin(), tokio::io::stdout()).await;
            });
        }
        Some(cmd @ ("search" | "outline" | "read" | "refs"))
            if args.iter().any(|a| a == "--no-ipc") =>
        {
            let result = agyrs_mcp::build_cli_runtime()
                .block_on(agyrs_mcp::cli::run_cli_subcommand(cmd, &args[1..], None));
            agyrs_mcp::emit_cli_outcome_sync(result);
        }
        _ => std::process::exit(2),
    }
}
