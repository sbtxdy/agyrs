use super::clap_args::{CommonClapArgs, SemanticPositionArgs, parse_subcommand_args};
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::Parser;
use serde_json::{Map, Value};
use std::sync::Arc;

#[derive(Debug, clap::Args)]
struct SemanticArgs {
    #[arg(long)]
    path: Option<String>,
    #[command(flatten)]
    position: SemanticPositionArgs,
    #[command(flatten)]
    common: CommonClapArgs,
}

#[derive(Debug, Parser)]
struct ActionArgs {
    #[command(flatten)]
    shared: SemanticArgs,
    #[arg(long)]
    session_id: Option<String>,
    #[arg(long)]
    action_id: Option<String>,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Parser)]
struct InspectArgs {
    #[command(flatten)]
    shared: SemanticArgs,
    #[arg(long)]
    warmup: bool,
    #[arg(long)]
    mode: Option<String>,
    #[arg(long)]
    timeout_ms: Option<usize>,
    #[arg(long)]
    type_hints: bool,
    #[command(flatten)]
    limit: super::clap_args::MaxResultsArg,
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
    let help = || CliOutcome::ok(super::subcommand_help_text(command).unwrap_or_default());
    let mut flags = Map::new();
    let cli = if inspect {
        let Some(cli) = parse_subcommand_args::<InspectArgs>(command, args)? else {
            return Ok(help());
        };
        insert_opt(&mut flags, "max_results", cli.limit.max_results);
        insert_opt(&mut flags, "mode", cli.mode);
        insert_opt(&mut flags, "timeout_ms", cli.timeout_ms);
        if cli.type_hints {
            flags.insert("type_hints".into(), Value::Bool(true));
        }
        if cli.warmup {
            flags.insert("warmup".into(), Value::Bool(true));
        }
        cli.shared
    } else {
        let Some(cli) = parse_subcommand_args::<ActionArgs>(command, args)? else {
            return Ok(help());
        };
        insert_opt(&mut flags, "action_id", cli.action_id);
        insert_opt(&mut flags, "session_id", cli.session_id);
        if cli.dry_run {
            flags.insert("dry_run".into(), Value::Bool(true));
        }
        cli.shared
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
    payload.extend(flags);
    cli.position.insert_into_payload(&mut payload);
    common.raise_default_max_bytes_for_json_max_chars(&payload);
    insert_opt(&mut payload, "max_chars", common.max_chars);
    super::options::validate_lsp_budget(&payload)?;
    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    let has_local_policy = !inspect && super::options::has_env_write_dir_policy();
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
