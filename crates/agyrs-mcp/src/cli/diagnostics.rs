use super::clap_args::{
    CommonTimeoutArgs, MaxResultsArg, PathFlagsArgs, ordered_paths, parse_subcommand_args_with,
};
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{Args, FromArgMatches, Parser};
use serde_json::{Map, Value, json};
use std::sync::Arc;

#[derive(Debug, Default, Args)]
pub(super) struct DiagnosticsFlags {
    #[arg(long)]
    pub severity: Option<String>,
}

impl DiagnosticsFlags {
    pub(super) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        insert_opt(payload, "severity", self.severity.as_deref());
    }
}

#[derive(Debug, Parser)]
struct DiagnosticsCliArgs {
    #[command(flatten)]
    path_flags: PathFlagsArgs,
    #[command(flatten)]
    flags: DiagnosticsFlags,
    #[command(flatten)]
    max_results: MaxResultsArg,
    #[command(flatten)]
    common: CommonTimeoutArgs,
    paths: Vec<String>,
}

pub(super) async fn run_diagnostics_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let Some((cli, paths)) =
        parse_subcommand_args_with::<DiagnosticsCliArgs, _>("diagnostics", args, |matches| {
            let paths = ordered_paths(matches, "paths", false);
            Ok((DiagnosticsCliArgs::from_arg_matches_mut(matches)?, paths))
        })?
    else {
        return Ok(CliOutcome::ok(
            super::subcommand_help_text("diagnostics").unwrap_or_default(),
        ));
    };

    let common = cli.common.into_common_flags();

    let (mut payload, json_cwd) = if common.wants_json(!paths.is_empty(), stdin_override) {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional paths with --json-stdin / --json-file.",
            ));
        }
        common
            .load_json_object(
                stdin_override,
                "diagnostics",
                None,
                None,
                "Error: `diagnostics` JSON input must be an object ({path|paths,...}).",
            )
            .await?
    } else {
        (Map::new(), None)
    };

    if !paths.is_empty() {
        payload.insert("paths".to_string(), json!(paths));
    }
    cli.flags.insert_into_payload(&mut payload);
    insert_opt(&mut payload, "max_results", cli.max_results.max_results);

    if payload.get("path").is_none()
        && payload.get("file").is_none()
        && payload.get("paths").is_none()
    {
        return Err(CliOutcome::usage_err(
            "Error: `diagnostics` requires at least one file path. Run `agyrs diagnostics --help`.",
        ));
    }

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    if let Some(out) =
        try_forward_cli_ipc("diagnostics", &mut payload, &cwd, &cfg, common.no_ipc).await
    {
        return Ok(out);
    }

    let out = crate::lsp_tools::run_diagnostics_tool(
        Value::Object(payload),
        &cwd,
        cfg,
        Arc::new(TreeSitterAstAnalyzer),
        None,
    )
    .await;
    LspManager::global().shutdown_all().await;
    Ok(CliOutcome::from_tool_output(out))
}
