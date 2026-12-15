use super::clap_args::{CommonBaseArgs, parse_subcommand_args};
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_lsp::LspManager;
use clap::Parser;
use serde_json::{Map, Value};

#[derive(Debug, Parser)]
struct LspCliArgs {
    #[arg(long)]
    action: Option<String>,
    #[arg(long, alias = "lang")]
    language: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    path: Option<String>,
    #[command(flatten)]
    common: CommonBaseArgs,
    positionals: Vec<String>,
}

pub(super) async fn run_lsp_cli(args: &[String]) -> Result<CliOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<LspCliArgs>("lsp", args)? else {
        return Ok(CliOutcome::ok(
            super::subcommand_help_text("lsp").unwrap_or_default(),
        ));
    };

    let mut action = cli.action;
    let mut language = cli.language;
    for pos in cli.positionals {
        if action.is_none() {
            action = Some(pos);
        } else if language.is_none() {
            language = Some(pos);
        } else {
            return Err(CliOutcome::usage_err(format!(
                "Error: unexpected positional argument '{pos}'."
            )));
        }
    }

    let common = cli.common.into_common_flags();
    let mut payload = Map::new();
    insert_opt(&mut payload, "action", action);
    insert_opt(&mut payload, "language", language);
    insert_opt(&mut payload, "path", cli.path);

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), None)?;
    let cfg = common.runtime_config();
    if let Some(out) =
        try_forward_cli_ipc("lsp_status", &mut payload, &cwd, &cfg, common.no_ipc).await
    {
        return Ok(out);
    }

    let out =
        crate::lsp_tools::run_lsp_status_tool(Value::Object(payload), &cwd, cfg.inline_max_bytes)
            .await;
    LspManager::global().shutdown_all().await;
    Ok(CliOutcome::from_tool_output(out))
}
