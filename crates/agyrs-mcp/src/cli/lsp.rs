use super::options::{
    CliOutcome, CommonCliFlags, insert_opt, resolve_cli_cwd, split_flag, take_value,
    try_forward_cli_ipc, unknown_option_error,
};
use agyrs_lsp::LspManager;
use serde_json::{Map, Value};

pub(super) async fn run_lsp_cli(args: &[String]) -> Result<CliOutcome, CliOutcome> {
    let mut action: Option<String> = None;
    let mut language: Option<String> = None;
    let mut path: Option<String> = None;
    let mut common = CommonCliFlags::new();

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(CliOutcome::ok(
                    super::subcommand_help_text("lsp").unwrap_or_default(),
                ));
            }
            "--action" => action = Some(take_value(args, &mut i, inline, flag)?),
            "--language" | "--lang" => language = Some(take_value(args, &mut i, inline, flag)?),
            "--path" => path = Some(take_value(args, &mut i, inline, flag)?),
            _ if common.try_parse_flag(flag, inline, args, &mut i, false, false)? => {}
            other if other.starts_with('-') => return Err(unknown_option_error("lsp", other)),
            pos => {
                if action.is_none() {
                    action = Some(pos.to_string());
                } else if language.is_none() {
                    language = Some(pos.to_string());
                } else {
                    return Err(CliOutcome::usage_err(format!(
                        "Error: unexpected positional argument '{pos}'."
                    )));
                }
            }
        }
        i += 1;
    }

    let mut payload = Map::new();
    insert_opt(&mut payload, "action", action);
    insert_opt(&mut payload, "language", language);
    insert_opt(&mut payload, "path", path);

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), None)?;
    let cfg = common.runtime_config();
    if let Some(out) =
        try_forward_cli_ipc("lsp_status", &mut payload, &cwd, &cfg, common.no_ipc).await
    {
        return Ok(out);
    }

    let out = crate::lsp_tools::run_lsp_status_tool(Value::Object(payload), &cwd).await;
    LspManager::global().shutdown_all().await;
    Ok(CliOutcome::from_tool_output(out))
}
