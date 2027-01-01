use super::clap_args::{CommonBaseArgs, parse_cli_bool, parse_subcommand_args};
use super::options::{
    CliOutcome, CommonCliFlags, insert_opt, resolve_cli_cwd, try_forward_cli_ipc,
};
use clap::Parser;
use serde_json::{Map, Value, json};

#[derive(Debug, Parser)]
pub(super) struct ChangesCliArgs {
    #[arg(long)]
    target: Option<String>,
    #[arg(long)]
    result_offset: Option<usize>,
    #[arg(long)]
    resume: bool,
    #[arg(long)]
    read_coverage: bool,
    #[arg(long)]
    expected_rev: Option<String>,
    #[arg(long)]
    session_id: Option<String>,
    #[command(flatten)]
    common: CommonBaseArgs,
}

pub(super) async fn run_changes_cli(
    args: &[String],
    stdin: Option<&str>,
    include_verification: bool,
) -> Result<CliOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<ChangesCliArgs>("changes", args)? else {
        return Ok(CliOutcome::ok(
            super::subcommand_help_text("changes").unwrap_or_default(),
        ));
    };
    let common = cli.common.into_common_flags();
    let (mut payload, json_cwd) = if common.wants_json(cli.target.is_some(), stdin) {
        common
            .load_json_object(stdin, "changes", None, None, "Expected a changes object.")
            .await?
    } else {
        (Map::new(), None)
    };
    insert_opt(&mut payload, "target", cli.target);
    insert_opt(&mut payload, "result_offset", cli.result_offset);
    if cli.resume {
        payload.insert("resume".into(), json!(true));
    }
    if cli.read_coverage {
        payload.insert("read_coverage".into(), json!(true));
    }
    insert_opt(&mut payload, "expected_rev", cli.expected_rev);
    insert_opt(&mut payload, "session_id", cli.session_id);
    if !include_verification {
        payload.insert("_omit_verification".into(), Value::Bool(true));
    }
    forward_session("changes", "Changes", payload, common, json_cwd.as_deref()).await
}

#[derive(Debug, Parser)]
struct CheckpointCliArgs {
    #[arg(long)]
    plan_rev: Option<String>,
    #[arg(long = "path", allow_hyphen_values = true)]
    paths: Vec<String>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    dry_run: Option<bool>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    force: Option<bool>,
    #[arg(long)]
    session_id: Option<String>,
    #[command(flatten)]
    common: CommonBaseArgs,
    words: Vec<String>,
}

fn checkpoint_action(words: &[String]) -> Result<Map<String, Value>, CliOutcome> {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let mut payload = Map::new();
    let action = match words.as_slice() {
        ["list"] => "list",
        ["mark", label] => {
            payload.insert("label".into(), json!(label));
            "mark"
        }
        ["rollback", target] => {
            payload.insert("target".into(), json!(target));
            "rollback"
        }
        ["diff", target] => {
            payload.insert("target".into(), json!(target));
            "diff"
        }
        _ => {
            return Err(CliOutcome::usage_err(
                "Use mark LABEL, list, diff TARGET or rollback TARGET.",
            ));
        }
    };
    payload.insert("action".into(), json!(action));
    Ok(payload)
}

#[cfg(test)]
pub(super) fn parse_readme_args(args: &[String]) -> Result<(), CliOutcome> {
    let cli = parse_subcommand_args::<CheckpointCliArgs>("checkpoint", args)?
        .ok_or_else(|| CliOutcome::usage_err("expected a checkpoint action"))?;
    if cli.common.into_common_flags().wants_json(true, None) {
        return Err(CliOutcome::usage_err("expected a positional action"));
    }
    checkpoint_action(&cli.words).map(|_| ())
}

pub(super) async fn run_checkpoint_cli(
    args: &[String],
    stdin: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let Some(cli) = parse_subcommand_args::<CheckpointCliArgs>("checkpoint", args)? else {
        return Ok(CliOutcome::ok(
            super::subcommand_help_text("checkpoint").unwrap_or_default(),
        ));
    };

    let common = cli.common.into_common_flags();
    let (mut payload, json_cwd) = if common.wants_json(!cli.words.is_empty(), stdin) {
        if !cli.words.is_empty() {
            return Err(CliOutcome::usage_err(
                "Use either JSON input or positional action/target.",
            ));
        }
        common
            .load_json_object(
                stdin,
                "checkpoint",
                None,
                None,
                "Expected a checkpoint action object.",
            )
            .await?
    } else {
        (checkpoint_action(&cli.words)?, None)
    };
    insert_opt(&mut payload, "plan_rev", cli.plan_rev);
    if let Some(val) = cli.dry_run {
        payload.insert("dry_run".into(), json!(val));
    }
    if let Some(val) = cli.force {
        payload.insert("force".into(), json!(val));
    }
    if let Some(sid) = cli.session_id {
        payload.insert("session_id".into(), json!(sid));
    }
    if !cli.paths.is_empty() {
        payload.insert("paths".into(), json!(cli.paths));
    }
    forward_session(
        "checkpoint",
        "Checkpoint",
        payload,
        common,
        json_cwd.as_deref(),
    )
    .await
}

async fn forward_session(
    tool: &str,
    title: &str,
    mut payload: Map<String, Value>,
    common: CommonCliFlags,
    json_cwd: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd)?;
    let cfg = common.runtime_config();
    if common.no_ipc || crate::ipc::ipc_disabled_by_env() {
        let reason = if common.no_ipc {
            "--no-ipc"
        } else {
            crate::ipc::ENV_NO_IPC
        };
        return Ok(CliOutcome::tool_err(format!(
            "{title} requires resident MCP session IPC, but IPC is disabled by {reason}. Omit --no-ipc (and unset AGYRS_NO_IPC) and run agyrs mcp --ipc with the workspace root."
        )));
    }
    Ok(
        try_forward_cli_ipc(tool, &mut payload, &cwd, &cfg, false)
            .await
            .unwrap_or_else(|| {
                CliOutcome::tool_err(format!(
                    "No available resident session for '{tool}' in this workspace. Check the workspace root, --tools and --ipc on the MCP server."
                ))
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn checkpoint_cli_reports_disabled_ipc_and_validates_bool_flags() {
        let dir = std::env::temp_dir().join(format!("agyrs-checkpoint-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let no_ipc_out = run_checkpoint_cli(&vec_s(&["--cwd", &cwd, "--no-ipc", "list"]), None)
            .await
            .expect("no-ipc returns tool_err outcome");
        assert_eq!(no_ipc_out.exit_code, 1);
        assert!(
            no_ipc_out.stderr.contains("disabled by --no-ipc"),
            "stderr: {}",
            no_ipc_out.stderr
        );

        let override_out = run_checkpoint_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--no-ipc",
                "--dry-run=false",
                "--force=false",
                "--json-stdin",
            ]),
            Some(r#"{"action":"rollback","target":"last","dry_run":true,"force":true}"#),
        )
        .await
        .expect("bool=false parses cleanly");
        assert_eq!(override_out.exit_code, 1);
        assert!(override_out.stderr.contains("disabled by --no-ipc"));

        let bad_bool = run_checkpoint_cli(&vec_s(&["--dry-run=maybe", "list"]), None)
            .await
            .expect_err("invalid --dry-run value must fail");
        assert_eq!(bad_bool.exit_code, 2);

        let with_sid = run_checkpoint_cli(
            &vec_s(&["--cwd", &cwd, "--no-ipc", "--session-id", "cp-s1", "list"]),
            None,
        )
        .await
        .expect("checkpoint --session-id parses cleanly");
        assert_eq!(with_sid.exit_code, 1);
        assert!(with_sid.stderr.contains("disabled by --no-ipc"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
