use super::options::{
    CliOutcome, CommonCliFlags, parse_inline_bool_flag, resolve_cli_cwd, split_flag, take_value,
    try_forward_cli_ipc, unknown_option_error,
};
use serde_json::{Map, json};

pub(super) async fn run_checkpoint_cli(
    args: &[String],
    stdin: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut common = CommonCliFlags::new();
    let mut words = Vec::new();
    let mut paths = Vec::new();
    let mut dry: Option<bool> = None;
    let mut force: Option<bool> = None;
    let mut session_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "--path" => paths.push(take_value(args, &mut i, inline, flag)?),
            "--dry-run" => dry = Some(parse_inline_bool_flag("--dry-run", inline)?),
            "--force" => force = Some(parse_inline_bool_flag("--force", inline)?),
            "--session-id" => session_id = Some(take_value(args, &mut i, inline, flag)?),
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
    if let Some(val) = dry {
        payload.insert("dry_run".into(), json!(val));
    }
    if let Some(val) = force {
        payload.insert("force".into(), json!(val));
    }
    if let Some(sid) = session_id {
        payload.insert("session_id".into(), json!(sid));
    }
    if !paths.is_empty() {
        payload.insert("paths".into(), json!(paths));
    }
    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    if common.no_ipc || crate::ipc::ipc_disabled_by_env() {
        let reason = if common.no_ipc {
            "--no-ipc"
        } else {
            crate::ipc::ENV_NO_IPC
        };
        return Ok(CliOutcome::tool_err(format!(
            "Checkpoint requires resident MCP session IPC, but IPC is disabled by {reason}. Omit --no-ipc (and unset AGYRS_NO_IPC) and run agyrs mcp --ipc with the workspace root."
        )));
    }
    Ok(
        try_forward_cli_ipc("checkpoint", &mut payload, &cwd, &cfg, false)
            .await
            .unwrap_or_else(|| {
                CliOutcome::tool_err(
                    "No resident checkpoint session for this workspace. Use agyrs mcp --ipc with the workspace root.",
                )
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
