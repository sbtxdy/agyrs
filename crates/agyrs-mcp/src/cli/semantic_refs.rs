use super::options::{
    CliOutcome, CommonCliFlags, insert_opt, parse_inline_bool_flag, resolve_cli_cwd, split_flag,
    take_int_flag, take_value, try_forward_cli_ipc, unknown_option_error,
};
use agyrs_lsp::LspManager;
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Map, Value, json};
use std::sync::Arc;

pub(super) async fn run_semantic_refs_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut path: Option<String> = None;
    let mut line: Option<usize> = None;
    let mut character: Option<usize> = None;
    let mut symbol: Option<String> = None;
    let mut include_declaration: Option<bool> = None;
    let mut max_results: Option<usize> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut def_file: Option<String> = None;
    let mut exclude_tests: Option<bool> = None;
    let mut common = CommonCliFlags::new();
    let mut positionals: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(CliOutcome::ok(
                    super::subcommand_help_text("semantic-refs").unwrap_or_default(),
                ));
            }
            "--path" => path = Some(take_value(args, &mut i, inline, flag)?),
            "--line" => line = Some(take_int_flag(args, &mut i, inline, flag, 1, usize::MAX)?),
            "--character" => {
                character = Some(take_int_flag(args, &mut i, inline, flag, 0, usize::MAX)?)
            }
            "--symbol" => symbol = Some(take_value(args, &mut i, inline, flag)?),
            "--include-declaration" => {
                include_declaration = Some(parse_inline_bool_flag(flag, inline)?)
            }
            "--max-results" => {
                max_results = Some(take_int_flag(args, &mut i, inline, flag, 1, 200)?)
            }
            "--scope" => paths.push(take_value(args, &mut i, inline, flag)?),
            "--def-file" => def_file = Some(take_value(args, &mut i, inline, flag)?),
            "--exclude-tests" => exclude_tests = Some(parse_inline_bool_flag(flag, inline)?),
            _ if common.try_parse_flag(flag, inline, args, &mut i, false, true)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("semantic-refs", other));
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
                "semantic-refs",
                None,
                None,
                "Error: `semantic-refs` JSON input must be an object ({path|symbol,...}).",
            )
            .await?
    } else {
        for pos in positionals {
            if path.is_none() && (pos.contains('.') || pos.contains('/') || pos.contains('\\')) {
                path = Some(pos);
            } else if symbol.is_none() {
                symbol = Some(pos);
            } else {
                paths.push(pos);
            }
        }
        (Map::new(), None)
    };

    insert_opt(&mut payload, "path", path);
    insert_opt(&mut payload, "line", line);
    insert_opt(&mut payload, "character", character);
    insert_opt(&mut payload, "symbol", symbol);
    insert_opt(&mut payload, "include_declaration", include_declaration);
    insert_opt(&mut payload, "max_results", max_results);
    if !paths.is_empty() {
        payload.insert("paths".to_string(), json!(paths));
    }
    insert_opt(&mut payload, "def_file", def_file);
    insert_opt(&mut payload, "exclude_tests", exclude_tests);

    if payload.get("path").is_none() && payload.get("symbol").is_none() {
        return Err(CliOutcome::usage_err(
            "Error: `semantic-refs` requires --path / positional <FILE> or --symbol <NAME>. Run `agyrs semantic-refs --help`.",
        ));
    }

    let cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let cfg = common.runtime_config();
    if let Some(out) =
        try_forward_cli_ipc("semantic_refs", &mut payload, &cwd, &cfg, common.no_ipc).await
    {
        return Ok(out);
    }

    let out = crate::lsp_tools::run_semantic_refs_tool(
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
