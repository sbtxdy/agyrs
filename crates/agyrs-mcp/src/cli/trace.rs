use super::clap_args::{CommonClapArgs, MaxResultsArg, parse_subcommand_args};
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::Parser;
use serde_json::{Map, Value};
use std::sync::Arc;

#[derive(Debug, Parser)]
struct TraceArgs {
    symbol: Option<String>,
    #[arg(long)]
    path: Option<String>,
    #[arg(long)]
    line: Option<usize>,
    #[arg(long)]
    direction: Option<String>,
    #[arg(long)]
    to: Option<String>,
    #[arg(long)]
    to_path: Option<String>,
    #[arg(long)]
    to_line: Option<usize>,
    #[arg(long)]
    max_depth: Option<usize>,
    #[arg(long)]
    semantic: bool,
    #[command(flatten)]
    limit: MaxResultsArg,
    #[command(flatten)]
    common: CommonClapArgs,
}

pub(super) async fn run_trace_cli(
    args: &[String],
    stdin: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<TraceArgs>("trace", args)? else {
        return Ok(CliOutcome::ok(
            super::subcommand_help_text("trace").unwrap_or_default(),
        ));
    };
    let mut common = cli.common.into_common_flags();
    let (mut payload, json_cwd) = if common.wants_json(cli.symbol.is_some(), stdin) {
        if cli.symbol.is_some() {
            return Err(CliOutcome::usage_err(
                "Do not mix positional symbol and JSON.",
            ));
        }
        common
            .load_json_object(stdin, "trace", None, None, "Error: expected a JSON object.")
            .await?
    } else {
        (Map::new(), None)
    };
    insert_opt(&mut payload, "symbol", cli.symbol);
    insert_opt(&mut payload, "path", cli.path);
    insert_opt(&mut payload, "line", cli.line);
    insert_opt(&mut payload, "direction", cli.direction);
    insert_opt(&mut payload, "to", cli.to);
    insert_opt(&mut payload, "to_path", cli.to_path);
    insert_opt(&mut payload, "to_line", cli.to_line);
    insert_opt(&mut payload, "max_depth", cli.max_depth);
    insert_opt(&mut payload, "max_results", cli.limit.max_results);
    if cli.semantic {
        payload.insert("semantic".into(), Value::Bool(true));
    }
    common.raise_default_max_bytes_for_json_max_chars(&payload);
    insert_opt(&mut payload, "max_chars", common.max_chars);
    super::options::validate_lsp_budget(&payload)?;
    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    if let Some(out) = try_forward_cli_ipc("trace", &mut payload, &cwd, &cfg, common.no_ipc).await {
        return Ok(out);
    }
    let out = crate::trace::run_trace_tool(
        Value::Object(payload),
        &cwd,
        cfg,
        Arc::new(TreeSitterAstAnalyzer),
        None,
        &[],
    )
    .await;
    LspManager::global().shutdown_all().await;
    Ok(CliOutcome::from_tool_output(out))
}
