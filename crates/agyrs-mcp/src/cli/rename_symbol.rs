use super::clap_args::{
    CommonTimeoutArgs, SemanticPositionArgs, parse_cli_bool, parse_ranged_int,
    parse_subcommand_args,
};
use super::options::{CliOutcome, insert_opt, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_core::limits::{MAX_VERIFY_TIMEOUT_MS, MIN_VERIFY_TIMEOUT_MS};
use agyrs_edits::SyntaxCheckMode;
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use clap::Parser;
use serde_json::{Map, Value};
use std::str::FromStr;
use std::sync::Arc;

fn parse_syntax_check(raw: &str) -> Result<String, String> {
    let mode = SyntaxCheckMode::from_str(raw)
        .map_err(|()| format!("invalid --syntax-check '{raw}' (expected off, warn, or strict)"))?;
    Ok(match mode {
        SyntaxCheckMode::Off => "off",
        SyntaxCheckMode::Warn => "warn",
        SyntaxCheckMode::Strict => "strict",
    }
    .to_string())
}

fn parse_verify_foreground_wait_ms(raw: &str) -> Result<usize, String> {
    parse_ranged_int(
        raw,
        "--verify-foreground-wait-ms",
        1,
        MAX_VERIFY_TIMEOUT_MS as usize,
    )
}

fn parse_verify_timeout_ms(raw: &str) -> Result<usize, String> {
    parse_ranged_int(
        raw,
        "--verify-timeout-ms",
        MIN_VERIFY_TIMEOUT_MS as usize,
        MAX_VERIFY_TIMEOUT_MS as usize,
    )
}

fn parse_max_verify_chars(raw: &str) -> Result<usize, String> {
    parse_ranged_int(raw, "--max-verify-chars", 1, 1_048_576)
}

#[derive(Debug, Parser)]
struct RenameSymbolCliArgs {
    #[arg(long, allow_hyphen_values = true)]
    path: Option<String>,
    #[command(flatten)]
    position: SemanticPositionArgs,
    #[arg(long)]
    new_name: Option<String>,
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
    show_diff: Option<bool>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    strict_rev: Option<bool>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    auto_mark: Option<bool>,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    rollback_on_verify_fail: Option<bool>,
    #[arg(long)]
    plan_id: Option<String>,
    #[arg(long, value_parser = parse_syntax_check)]
    syntax_check: Option<String>,
    #[arg(long)]
    verify: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    verify_cwd: Option<String>,
    #[arg(long)]
    verify_shell: Option<String>,
    #[arg(long, value_parser = parse_verify_foreground_wait_ms)]
    verify_foreground_wait_ms: Option<usize>,
    #[arg(long, value_parser = parse_verify_timeout_ms)]
    verify_timeout_ms: Option<usize>,
    #[arg(long, value_parser = parse_max_verify_chars)]
    max_verify_chars: Option<usize>,
    #[arg(long)]
    session_id: Option<String>,
    #[command(flatten)]
    common: CommonTimeoutArgs,
    positionals: Vec<String>,
}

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
    let Some(cli) = parse_subcommand_args::<RenameSymbolCliArgs>("rename-symbol", args)? else {
        return Ok(CliOutcome::ok(
            super::subcommand_help_text("rename-symbol").unwrap_or_default(),
        ));
    };

    let mut path = cli.path;
    let mut new_name = cli.new_name;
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
                "rename-symbol",
                None,
                None,
                "Error: `rename-symbol` JSON input must be an object ({path,new_name,...}).",
            )
            .await?
    } else {
        let mut pos_iter = cli.positionals.into_iter();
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
    cli.position.insert_into_payload(&mut payload);
    insert_opt(&mut payload, "new_name", new_name);
    insert_opt(&mut payload, "dry_run", cli.dry_run);
    insert_opt(&mut payload, "show_diff", cli.show_diff);
    insert_opt(&mut payload, "strict_rev", cli.strict_rev);
    insert_opt(&mut payload, "auto_mark", cli.auto_mark);
    insert_opt(
        &mut payload,
        "rollback_on_verify_fail",
        cli.rollback_on_verify_fail,
    );
    insert_opt(&mut payload, "plan_id", cli.plan_id);
    insert_opt(&mut payload, "syntax_check", cli.syntax_check);
    insert_opt(&mut payload, "verify", cli.verify);
    insert_opt(&mut payload, "verify_cwd", cli.verify_cwd);
    insert_opt(&mut payload, "verify_shell", cli.verify_shell);
    insert_opt(
        &mut payload,
        "verify_foreground_wait_ms",
        cli.verify_foreground_wait_ms,
    );
    insert_opt(&mut payload, "verify_timeout_ms", cli.verify_timeout_ms);
    insert_opt(&mut payload, "max_verify_chars", cli.max_verify_chars);
    insert_opt(&mut payload, "session_id", cli.session_id);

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
    let has_local_policy = super::options::has_env_write_dir_policy();
    if !has_local_policy
        && let Some(out) =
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
        !common.no_ipc,
    )
    .await;
    LspManager::global().shutdown_all().await;
    Ok(CliOutcome::from_tool_output(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_flags_preserve_explicit_false_and_plan_id() {
        let id = "a".repeat(64);
        let parsed = RenameSymbolCliArgs::try_parse_from([
            "rename-symbol",
            "app.ts",
            "newName",
            "--strict-rev=false",
            "--auto-mark",
            "--rollback-on-verify-fail",
            "--verify",
            "exit 1",
            "--plan-id",
            &id,
        ])
        .unwrap();
        assert_eq!(parsed.strict_rev, Some(false));
        assert_eq!(parsed.auto_mark, Some(true));
        assert_eq!(parsed.rollback_on_verify_fail, Some(true));
        assert_eq!(parsed.plan_id, Some(id));
    }
}
