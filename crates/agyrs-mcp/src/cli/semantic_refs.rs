use super::clap_args::{
    CommonTimeoutArgs, DefFileArg, ExcludeTestsArg, MaxResultsArg, SemanticPositionArgs,
    parse_cli_bool, parse_subcommand_args,
};
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::{Args, Parser};
use serde_json::{Map, Value, json};
use std::sync::Arc;

#[derive(Debug, Default, Args)]
pub(super) struct SemanticRefsFlags {
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    pub include_declaration: Option<bool>,
}

impl SemanticRefsFlags {
    pub(super) fn insert_into_payload(&self, payload: &mut Map<String, Value>) {
        insert_opt(payload, "include_declaration", self.include_declaration);
    }
}

#[derive(Debug, Parser)]
struct SemanticRefsCliArgs {
    #[arg(long, allow_hyphen_values = true)]
    path: Option<String>,
    #[command(flatten)]
    position: SemanticPositionArgs,
    #[command(flatten)]
    flags: SemanticRefsFlags,
    #[command(flatten)]
    max_results: MaxResultsArg,
    #[arg(long = "scope", allow_hyphen_values = true)]
    scopes: Vec<String>,
    #[command(flatten)]
    def_file: DefFileArg,
    #[command(flatten)]
    exclude_tests: ExcludeTestsArg,
    #[command(flatten)]
    common: CommonTimeoutArgs,
    positionals: Vec<String>,
}

pub(super) async fn run_semantic_refs_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<SemanticRefsCliArgs>("semantic-refs", args)? else {
        return Ok(CliOutcome::ok(
            super::subcommand_help_text("semantic-refs").unwrap_or_default(),
        ));
    };

    let mut path = cli.path;
    let mut position = cli.position;
    let mut paths = cli.scopes;
    let common = cli.common.into_common_flags();

    let (mut payload, json_cwd) = if common.wants_json(!cli.positionals.is_empty(), stdin_override)
    {
        if !cli.positionals.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional arguments with --json-stdin / --json-file.",
            ));
        }
        common
            .load_json_object(
                stdin_override,
                "semantic-refs",
                None,
                None,
                "Error: `semantic-refs` JSON input must be an object ({path|symbol,...}).",
            )
            .await?
    } else {
        for pos in cli.positionals {
            if path.is_none() && (pos.contains('.') || pos.contains('/') || pos.contains('\\')) {
                path = Some(pos);
            } else if position.symbol.is_none() {
                position.symbol = Some(pos);
            } else {
                paths.push(pos);
            }
        }
        (Map::new(), None)
    };

    insert_opt(&mut payload, "path", path);
    position.insert_into_payload(&mut payload);
    cli.flags.insert_into_payload(&mut payload);
    insert_opt(&mut payload, "max_results", cli.max_results.max_results);
    if !paths.is_empty() {
        payload.insert("paths".to_string(), json!(paths));
    }
    insert_opt(&mut payload, "def_file", cli.def_file.def_file);
    insert_opt(
        &mut payload,
        "exclude_tests",
        cli.exclude_tests.exclude_tests,
    );

    if payload.get("path").is_none() && payload.get("symbol").is_none() {
        return Err(CliOutcome::usage_err(
            "Error: `semantic-refs` requires --path / positional <FILE> or --symbol <NAME>. Run `agyrs semantic-refs --help`.",
        ));
    }

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    if let Some(out) =
        try_forward_cli_ipc("semantic_refs", &mut payload, &cwd, &cfg, common.no_ipc).await
    {
        return Ok(out);
    }

    let out = crate::lsp_tools::run_semantic_refs_tool(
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
