//! `agyrs verify` CLI subcommand adapter.

use super::CliOutcome;
use super::help::subcommand_help_text;
use super::options::{
    CLI_MAX_BYTES_CEILING, join_shell_tokens, mcp_camel_flag_hint, resolve_cli_cwd, split_flag,
    take_int_flag, take_value,
};
use crate::edit_services::EditServices;
use agyrs_core::limits::{
    DEFAULT_VERIFY_MAX_CHARS, DEFAULT_VERIFY_TIMEOUT_SEC, MIN_VERIFY_MAX_CHARS,
    resolve_inline_max_bytes,
};
use agyrs_edits::environment_session_id as environment_session;
use agyrs_verify::StandaloneVerifyConfig;

#[derive(clap::Parser)]
pub(super) struct DeltaArgs {
    #[arg(long)]
    no_ipc: bool,
    #[arg(long)]
    cwd: Option<String>,
    #[arg(long)]
    session_id: Option<String>,
    #[arg(long)]
    checkpoint: Option<String>,
    #[arg(long)]
    baseline: Option<String>,
    #[arg(long)]
    current_id: Option<String>,
    #[arg(long)]
    json: bool,
}

pub(super) async fn run_delta_cli(args: &[String]) -> Result<CliOutcome, CliOutcome> {
    let Some(cli) = super::clap_args::parse_subcommand_args::<DeltaArgs>("verify-delta", args)?
    else {
        return Ok(CliOutcome::ok(
            subcommand_help_text("verify-delta").unwrap_or_default(),
        ));
    };
    let cwd = resolve_cli_cwd(cli.cwd.as_deref(), None)?;
    let session = cli.session_id.or_else(environment_session);
    let mut payload = serde_json::Map::new();
    super::options::insert_opt(&mut payload, "session_id", session);
    super::options::insert_opt(&mut payload, "checkpoint", cli.checkpoint);
    super::options::insert_opt(&mut payload, "baseline", cli.baseline);
    super::options::insert_opt(&mut payload, "current_id", cli.current_id);
    let cfg = agyrs_core::ToolRuntimeConfig::default();
    let mut out = match crate::ipc::client::try_forward_tool(
        "verify_delta",
        &payload,
        &cwd,
        cfg.inline_max_bytes,
        cfg.call_timeout_secs,
        cli.no_ipc,
    )
    .await
    {
        Some(output) => output,
        None => crate::verify_delta::run(payload.into(), &cwd, None).await,
    };
    if cli.json
        && let Some(data) = &out.structured_content
    {
        out.text = data.to_string();
    }
    Ok(CliOutcome::from_tool_output(out))
}

pub(crate) async fn run_verify_cli(args: &[String]) -> Result<CliOutcome, CliOutcome> {
    run_verify_cli_with_services(args, &EditServices::default()).await
}

pub(super) struct VerifyArgs {
    cwd: Option<String>,
    record: bool,
    no_ipc: bool,
    session_id: Option<String>,
    config: StandaloneVerifyConfig,
    max_bytes_explicit: bool,
    command: String,
}

pub(super) fn parse_verify_args(args: &[String]) -> Result<Option<VerifyArgs>, CliOutcome> {
    let mut cwd: Option<String> = None;
    let mut record = false;
    let mut no_ipc = false;
    let mut session_id = None;
    let mut timeout_sec = DEFAULT_VERIFY_TIMEOUT_SEC;
    let mut max_chars = DEFAULT_VERIFY_MAX_CHARS;
    let mut max_bytes = resolve_inline_max_bytes(None);
    let mut max_bytes_explicit = false;
    let mut cmd_parts: Vec<String> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        if args[i] == "--" {
            cmd_parts.extend_from_slice(&args[i + 1..]);
            break;
        }
        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => return Ok(None),
            "--cwd" => cwd = Some(take_value(args, &mut i, inline_val, "--cwd")?),
            "--record" if inline_val.is_none() => record = true,
            "--no-ipc" if inline_val.is_none() => no_ipc = true,
            "--session-id" => session_id = Some(take_value(args, &mut i, inline_val, flag)?),
            "-t" | "--timeout" => {
                timeout_sec = take_int_flag(args, &mut i, inline_val, flag, 1, 3_600)?;
            }
            "--max-chars" => {
                max_chars = take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-chars",
                    MIN_VERIFY_MAX_CHARS,
                    CLI_MAX_BYTES_CEILING,
                )?;
            }
            "--max-bytes" => {
                max_bytes = take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-bytes",
                    256,
                    CLI_MAX_BYTES_CEILING,
                )?;
                max_bytes_explicit = true;
            }
            other if other.starts_with('-') => {
                if let Some(hint) = mcp_camel_flag_hint("verify", other) {
                    return Err(CliOutcome::usage_err(format!(
                        "Error: unknown option '{other}' for `verify`. {hint} Run `agyrs verify --help`."
                    )));
                }
                return Err(CliOutcome::usage_err(format!(
                    "Error: unknown option '{other}' for `verify`. Pass `--` before commands starting with `-`."
                )));
            }
            _ => {
                // Stop parsing `verify` flags once the target command starts so command flags
                // like `agyrs verify cargo test --workspace` pass straight through.
                cmd_parts.extend_from_slice(&args[i..]);
                break;
            }
        }
        i += 1;
    }

    if cmd_parts.is_empty() {
        return Err(CliOutcome::usage_err(
            "Error: missing <COMMAND> for `verify`. Run `agyrs verify --help`.",
        ));
    }

    if let Some(id) = &session_id
        && (!record || id.trim().is_empty() || id.chars().any(char::is_control))
    {
        return Err(CliOutcome::usage_err(
            "Use a nonempty --session-id with --record.",
        ));
    }
    Ok(Some(VerifyArgs {
        cwd,
        record,
        no_ipc,
        session_id,
        config: StandaloneVerifyConfig {
            timeout_sec,
            max_chars,
            max_bytes,
        },
        max_bytes_explicit,
        command: join_shell_tokens(&cmd_parts),
    }))
}

pub(super) async fn run_verify_cli_with_services(
    args: &[String],
    services: &EditServices,
) -> Result<CliOutcome, CliOutcome> {
    let Some(VerifyArgs {
        cwd,
        record,
        no_ipc,
        mut session_id,
        mut config,
        max_bytes_explicit,
        command,
    }) = parse_verify_args(args)?
    else {
        return Ok(CliOutcome::ok(subcommand_help_text("verify").unwrap_or("")));
    };
    let base_cwd = resolve_cli_cwd(cwd.as_deref(), None)?;
    if record && session_id.is_none() && environment_session().is_none() && !no_ipc {
        let mut scope = serde_json::Map::new();
        scope.insert("_recording_scope".into(), true.into());
        if let Some(output) = crate::ipc::client::try_forward_tool(
            "verify_delta",
            &scope,
            &base_cwd,
            config.max_bytes,
            2,
            false,
        )
        .await
        {
            if output.is_error {
                return Err(CliOutcome::from_tool_output(output));
            }
            if !output.text.trim().is_empty() {
                session_id = Some(output.text);
            }
        }
    }
    if !max_bytes_explicit {
        config.max_bytes = config
            .max_bytes
            .max(config.max_chars.saturating_add(512))
            .min(CLI_MAX_BYTES_CEILING);
    }

    let out = services
        .standalone_verify(&command, &base_cwd, record, session_id.as_deref(), config)
        .await;
    Ok(CliOutcome::from_tool_output(out))
}

#[cfg(test)]
mod tests {
    use super::run_verify_cli;

    #[tokio::test]
    async fn verify_cli_emits_camel_case_hint_for_max_chars_and_preserves_unknown_flag_guidance() {
        let args: Vec<String> = ["--maxChars", "500", "echo", "ok"]
            .into_iter()
            .map(String::from)
            .collect();
        let err = run_verify_cli(&args)
            .await
            .expect_err("--maxChars must fail with usage error");
        assert_eq!(err.exit_code, 2);
        assert!(
            err.stderr.contains("Hint:") && err.stderr.contains("'--max-chars'"),
            "stderr: {}",
            err.stderr
        );

        let unknown_args: Vec<String> = ["--bogus", "echo", "ok"]
            .into_iter()
            .map(String::from)
            .collect();
        let unknown_err = run_verify_cli(&unknown_args)
            .await
            .expect_err("unknown flag must fail with usage error");
        assert_eq!(unknown_err.exit_code, 2);
        assert!(
            unknown_err.stderr.contains("Pass `--`"),
            "stderr: {}",
            unknown_err.stderr
        );
    }
}
