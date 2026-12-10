use super::options::{
    CliOutcome, CommonCliFlags, insert_opt, resolve_cli_cwd, split_flag, take_int_flag, take_value,
    try_forward_cli_ipc, unknown_option_error,
};
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Map, Value, json};
use std::sync::Arc;

pub(super) async fn run_diagnostics_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut paths: Vec<String> = Vec::new();
    let mut severity: Option<String> = None;
    let mut max_results: Option<usize> = None;
    let mut common = CommonCliFlags::new();

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(CliOutcome::ok(
                    super::subcommand_help_text("diagnostics").unwrap_or_default(),
                ));
            }
            "-p" | "--path" => paths.push(take_value(args, &mut i, inline, flag)?),
            "--severity" => severity = Some(take_value(args, &mut i, inline, flag)?),
            "--max-results" => {
                max_results = Some(take_int_flag(args, &mut i, inline, flag, 1, 200)?)
            }
            _ if common.try_parse_flag(flag, inline, args, &mut i, false, true)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("diagnostics", other));
            }
            pos => paths.push(pos.to_string()),
        }
        i += 1;
    }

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
    insert_opt(&mut payload, "severity", severity);
    insert_opt(&mut payload, "max_results", max_results);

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
