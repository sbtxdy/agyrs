use super::clap_args::{CommonClapArgs, SemanticPositionArgs, parse_subcommand_args};
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::Parser;
use serde_json::{Map, Value};
use std::sync::Arc;

#[derive(Debug, Parser)]
struct SemanticArgs {
    #[arg(long)]
    path: Option<String>,
    #[arg(long)]
    action_id: Option<String>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    warmup: bool,
    #[command(flatten)]
    limit: super::clap_args::MaxResultsArg,
    #[command(flatten)]
    position: SemanticPositionArgs,
    #[command(flatten)]
    common: CommonClapArgs,
}

pub(super) async fn run(
    inspect: bool,
    args: &[String],
    stdin: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let (command, tool) = if inspect {
        ("inspect", "inspect")
    } else {
        ("code-actions", "code_actions")
    };
    let Some(cli) = parse_subcommand_args::<SemanticArgs>(command, args)? else {
        return Ok(CliOutcome::ok(
            super::subcommand_help_text(command).unwrap_or_default(),
        ));
    };
    let mut common = cli.common.into_common_flags();
    let (mut payload, json_cwd) = if common.wants_json(false, stdin) {
        common
            .load_json_object(stdin, command, None, None, "Error: expected a JSON object.")
            .await?
    } else {
        (Map::new(), None)
    };
    insert_opt(&mut payload, "path", cli.path);
    insert_opt(&mut payload, "action_id", cli.action_id);
    insert_opt(&mut payload, "max_results", cli.limit.max_results);
    if cli.warmup {
        payload.insert("warmup".into(), Value::Bool(true));
    }
    if cli.dry_run {
        payload.insert("dry_run".into(), Value::Bool(true));
    }
    cli.position.insert_into_payload(&mut payload);
    common.raise_default_max_bytes_for_json_max_chars(&payload);
    insert_opt(&mut payload, "max_chars", common.max_chars);
    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    let has_local_policy = !inspect
        && [
            agyrs_edits::ENV_READ_ONLY_DIRS,
            agyrs_edits::ENV_WRITABLE_DIRS,
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()));
    if !has_local_policy
        && let Some(out) = try_forward_cli_ipc(tool, &mut payload, &cwd, &cfg, common.no_ipc).await
    {
        return Ok(out);
    }
    let analyzer = Arc::new(TreeSitterAstAnalyzer);
    let out = if inspect {
        crate::inspect::run_inspect_tool(Value::Object(payload), &cwd, cfg, analyzer, None, &[])
            .await
    } else {
        crate::code_actions::run_code_actions(
            Value::Object(payload),
            &cwd,
            cfg,
            analyzer,
            crate::edit_services::EditServices::default(),
            crate::protocol::ToolCallOverrides::default(),
            !common.no_ipc,
        )
        .await
    };
    LspManager::global().shutdown_all().await;
    Ok(CliOutcome::from_tool_output(out))
}
