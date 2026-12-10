use super::options::{
    CliOutcome, CommonCliFlags, insert_opt, parse_inline_bool_flag, resolve_cli_cwd, split_flag,
    take_int_flag, take_value, try_forward_cli_ipc, unknown_option_error,
};
use agyrs_core::limits::{MAX_VERIFY_TIMEOUT_MS, MIN_VERIFY_TIMEOUT_MS};
use agyrs_edits::SyntaxCheckMode;
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Map, Value};
use std::str::FromStr;
use std::sync::Arc;

pub(super) async fn run_rename_symbol_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    run_rename_symbol_cli_with_services(
        args,
        stdin_override,
        &crate::edit_services::EditServices::default(),
    )
    .await
}

pub(super) async fn run_rename_symbol_cli_with_services(
    args: &[String],
    stdin_override: Option<&str>,
    services: &crate::edit_services::EditServices,
) -> Result<CliOutcome, CliOutcome> {
    let mut path: Option<String> = None;
    let mut line: Option<usize> = None;
    let mut character: Option<usize> = None;
    let mut symbol: Option<String> = None;
    let mut new_name: Option<String> = None;
    let mut dry_run: Option<bool> = None;
    let mut show_diff: Option<bool> = None;
    let mut strict_rev: Option<bool> = None;
    let mut syntax_check: Option<String> = None;
    let mut verify: Option<String> = None;
    let mut verify_cwd: Option<String> = None;
    let mut verify_shell: Option<String> = None;
    let mut verify_foreground_wait_ms: Option<usize> = None;
    let mut verify_timeout_ms: Option<usize> = None;
    let mut max_verify_chars: Option<usize> = None;
    let mut session_id: Option<String> = None;
    let mut common = CommonCliFlags::new();
    let mut positionals: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(CliOutcome::ok(
                    super::subcommand_help_text("rename-symbol").unwrap_or_default(),
                ));
            }
            "--path" => path = Some(take_value(args, &mut i, inline, flag)?),
            "--line" => line = Some(take_int_flag(args, &mut i, inline, flag, 1, usize::MAX)?),
            "--character" => {
                character = Some(take_int_flag(args, &mut i, inline, flag, 0, usize::MAX)?)
            }
            "--symbol" => symbol = Some(take_value(args, &mut i, inline, flag)?),
            "--new-name" => new_name = Some(take_value(args, &mut i, inline, flag)?),
            "--dry-run" => dry_run = Some(parse_inline_bool_flag(flag, inline)?),
            "--show-diff" => show_diff = Some(parse_inline_bool_flag(flag, inline)?),
            "--strict-rev" => strict_rev = Some(parse_inline_bool_flag(flag, inline)?),
            "--syntax-check" => {
                let raw = take_value(args, &mut i, inline, flag)?;
                let mode = SyntaxCheckMode::from_str(&raw).map_err(|()| {
                    CliOutcome::usage_err(format!(
                        "Error: invalid --syntax-check '{raw}' (expected off, warn, or strict)."
                    ))
                })?;
                syntax_check = Some(
                    match mode {
                        SyntaxCheckMode::Off => "off",
                        SyntaxCheckMode::Warn => "warn",
                        SyntaxCheckMode::Strict => "strict",
                    }
                    .to_string(),
                );
            }
            "--verify" => verify = Some(take_value(args, &mut i, inline, flag)?),
            "--verify-cwd" => verify_cwd = Some(take_value(args, &mut i, inline, flag)?),
            "--verify-shell" => verify_shell = Some(take_value(args, &mut i, inline, flag)?),
            "--verify-foreground-wait-ms" => {
                verify_foreground_wait_ms = Some(take_int_flag(
                    args,
                    &mut i,
                    inline,
                    flag,
                    1,
                    MAX_VERIFY_TIMEOUT_MS as usize,
                )?);
            }
            "--verify-timeout-ms" => {
                verify_timeout_ms = Some(take_int_flag(
                    args,
                    &mut i,
                    inline,
                    flag,
                    MIN_VERIFY_TIMEOUT_MS as usize,
                    MAX_VERIFY_TIMEOUT_MS as usize,
                )?);
            }
            "--max-verify-chars" => {
                max_verify_chars = Some(take_int_flag(args, &mut i, inline, flag, 1, 1_048_576)?);
            }
            "--session-id" => session_id = Some(take_value(args, &mut i, inline, flag)?),
            _ if common.try_parse_flag(flag, inline, args, &mut i, false, true)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("rename-symbol", other));
            }
            pos => positionals.push(pos.to_string()),
        }
        i += 1;
    }

    let (mut payload, json_cwd) = if common.wants_json(!positionals.is_empty(), stdin_override) {
        if !positionals.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional arguments with --json-stdin / --json-file.",
            ));
        }
        common
            .load_json_object(
                stdin_override,
                "rename-symbol",
                None,
                None,
                "Error: `rename-symbol` JSON input must be an object ({path,new_name,...}).",
            )
            .await?
    } else {
        let mut pos_iter = positionals.into_iter();
        if path.is_none() {
            path = pos_iter.next();
        }
        if new_name.is_none() {
            new_name = pos_iter.next();
        }
        if let Some(extra) = pos_iter.next() {
            return Err(CliOutcome::usage_err(format!(
                "Error: unexpected positional argument '{extra}'."
            )));
        }
        (Map::new(), None)
    };

    insert_opt(&mut payload, "path", path);
    insert_opt(&mut payload, "line", line);
    insert_opt(&mut payload, "character", character);
    insert_opt(&mut payload, "symbol", symbol);
    insert_opt(&mut payload, "new_name", new_name);
    insert_opt(&mut payload, "dry_run", dry_run);
    insert_opt(&mut payload, "show_diff", show_diff);
    insert_opt(&mut payload, "strict_rev", strict_rev);
    insert_opt(&mut payload, "syntax_check", syntax_check);
    insert_opt(&mut payload, "verify", verify);
    insert_opt(&mut payload, "verify_cwd", verify_cwd);
    insert_opt(&mut payload, "verify_shell", verify_shell);
    insert_opt(
        &mut payload,
        "verify_foreground_wait_ms",
        verify_foreground_wait_ms,
    );
    insert_opt(&mut payload, "verify_timeout_ms", verify_timeout_ms);
    insert_opt(&mut payload, "max_verify_chars", max_verify_chars);
    insert_opt(&mut payload, "session_id", session_id);

    if !payload
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || !payload
            .get("new_name")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    {
        return Err(CliOutcome::usage_err(
            "Error: `rename-symbol` requires <PATH> and <NEW_NAME> (or --path/--new-name). Run `agyrs rename-symbol --help`.",
        ));
    }

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    if let Some(out) =
        try_forward_cli_ipc("rename_symbol", &mut payload, &cwd, &cfg, common.no_ipc).await
    {
        return Ok(out);
    }

    let out = crate::lsp_rename::run_rename_symbol_tool(
        Value::Object(payload),
        &cwd,
        cfg,
        Arc::new(TreeSitterAstAnalyzer),
        services.clone(),
        crate::protocol::ToolCallOverrides::default(),
    )
    .await;
    LspManager::global().shutdown_all().await;
    Ok(CliOutcome::from_tool_output(out))
}
