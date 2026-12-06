use super::options::{
    CliOutcome, CommonCliFlags, resolve_cli_cwd, split_flag, take_value, try_forward_cli_ipc,
    unknown_option_error,
};
use serde_json::{Map, json};

pub(super) async fn run_checkpoint_cli(
    args: &[String],
    stdin: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut common = CommonCliFlags::new();
    let mut words = Vec::new();
    let mut paths = Vec::new();
    let mut dry = false;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "--path" => paths.push(take_value(args, &mut i, inline, flag)?),
            "--dry-run" if inline.is_none() => dry = true,
            "--force" if inline.is_none() => force = true,
            "-h" | "--help" => {
                return Ok(CliOutcome::ok(
                    super::subcommand_help_text("checkpoint").unwrap_or_default(),
                ));
            }
            _ if common.try_parse_flag(flag, inline, args, &mut i, false, false)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("checkpoint", other));
            }
            _ => words.push(args[i].as_str()),
        }
        i += 1;
    }
    let (mut payload, json_cwd) = if common.wants_json(!words.is_empty(), stdin) {
        if !words.is_empty() {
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
        let mut payload = Map::new();
        match words.as_slice() {
            ["list"] => {}
            ["mark", label] => {
                payload.insert("label".into(), json!(label));
            }
            ["rollback" | "diff", target] => {
                payload.insert("target".into(), json!(target));
            }
            _ => {
                return Err(CliOutcome::usage_err(
                    "Use mark LABEL, list, diff TARGET or rollback TARGET.",
                ));
            }
        }
        payload.insert("action".into(), json!(words[0]));
        (payload, None)
    };
    if dry {
        payload.insert("dry_run".into(), json!(true));
    }
    if force {
        payload.insert("force".into(), json!(true));
    }
    if !paths.is_empty() {
        payload.insert("paths".into(), json!(paths));
    }
    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    Ok(try_forward_cli_ipc("checkpoint",&mut payload,&cwd,&cfg,common.no_ipc).await
        .unwrap_or_else(|| CliOutcome::tool_err("No resident checkpoint session for this workspace. Use agyrs mcp --ipc with the workspace root.")))
}
