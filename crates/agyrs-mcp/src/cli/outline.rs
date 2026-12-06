//! `agyrs outline` CLI subcommand adapter.

use super::help::subcommand_help_text;
use super::options::{
    CliOutcome, CommonCliFlags, parse_encoding_flag, resolve_cli_cwd, split_flag, take_value,
    try_forward_cli_ipc, unknown_option_error,
};
use agyrs_outline::{parse_quick_outline_from_json, run_quick_outline_request};
use serde_json::{Map, Value, json};

fn push_csv_items(
    out: &mut Vec<String>,
    raw: &str,
    flag: &str,
    noun: &str,
    example: &str,
) -> Result<(), CliOutcome> {
    let before = out.len();
    out.extend(
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    );
    if out.len() == before {
        return Err(CliOutcome::usage_err(format!(
            "Error: '{flag}' requires at least one {noun} (e.g. '{example}')."
        )));
    }
    Ok(())
}

pub(crate) async fn run_outline_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut paths: Vec<String> = Vec::new();
    let mut filter: Option<String> = None;
    let mut symbols: Vec<String> = Vec::new();
    let mut kinds: Vec<String> = Vec::new();
    let mut view: Option<String> = None;
    let mut exported_only: Option<bool> = None;
    let mut signatures = false;
    let mut encoding: Option<String> = None;
    let mut common = CommonCliFlags::new();
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        if after_double_dash {
            paths.push(args[i].clone());
            i += 1;
            continue;
        }
        if args[i] == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }

        let (flag, inline_val) = split_flag(&args[i]);
        match flag {
            "-h" | "--help" => {
                return Ok(CliOutcome::ok(
                    subcommand_help_text("outline").unwrap_or(""),
                ));
            }
            "-f" | "--filter" => filter = Some(take_value(args, &mut i, inline_val, flag)?),
            "-s" | "--symbol" | "--symbols" => {
                let raw = take_value(args, &mut i, inline_val, flag)?;
                push_csv_items(
                    &mut symbols,
                    &raw,
                    flag,
                    "symbol name",
                    "Session::dispatch,main",
                )?;
            }
            "-k" | "--kinds" | "--type" => {
                let raw = take_value(args, &mut i, inline_val, flag)?;
                push_csv_items(&mut kinds, &raw, flag, "symbol kind", "struct,enum,fn")?;
            }
            "--view" => {
                let raw = take_value(args, &mut i, inline_val, "--view")?;
                let normalized = raw.trim().to_ascii_lowercase();
                if !matches!(normalized.as_str(), "auto" | "names" | "standard") {
                    return Err(CliOutcome::usage_err(format!(
                        "Error: invalid --view '{raw}'. Expected: auto, names, standard."
                    )));
                }
                view = Some(normalized);
            }
            "-e" | "--exported" | "--exported-only" => exported_only = Some(true),
            "--no-exported" => exported_only = Some(false),
            "--signatures" => signatures = true,
            "--encoding" => encoding = Some(take_value(args, &mut i, inline_val, "--encoding")?),
            _ if common.try_parse_flag(flag, inline_val, args, &mut i, true, false)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("outline", other));
            }
            pos => paths.push(pos.to_string()),
        }
        i += 1;
    }

    let parsed_encoding = match encoding.as_deref() {
        None => None,
        Some(raw) => Some(parse_encoding_flag(raw)?.1),
    };

    let (mut ipc_payload, json_cwd) = if common.wants_json(!paths.is_empty(), stdin_override) {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional file paths with --json-file / --json-stdin.",
            ));
        }
        let (payload, json_cwd) = common
            .load_json_object(
                stdin_override,
                "outline",
                Some("paths"),
                None,
                "Error: `outline` JSON input must be an object ({paths,...}) or array of paths.",
            )
            .await?;
        common.raise_default_max_bytes_for_json_max_chars(&payload);
        (payload, json_cwd)
    } else {
        if paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: provide at least one file path or directory (or --json-file / --json-stdin). Run `agyrs outline --help`.",
            ));
        }
        let mut map = Map::new();
        map.insert("paths".to_string(), json!(paths));
        (map, None)
    };

    if let Some(f) = filter {
        ipc_payload.insert("filter".to_string(), json!(f));
    }
    if !symbols.is_empty() {
        ipc_payload.insert("symbols".to_string(), json!(symbols));
    }
    if !kinds.is_empty() {
        ipc_payload.insert("kinds".to_string(), json!(kinds.join(",")));
    }
    if let Some(exp) = exported_only {
        ipc_payload.insert("exported_only".to_string(), json!(exp));
    }
    if signatures {
        ipc_payload.insert("signatures".to_string(), json!(true));
    }
    if let Some(v) = view {
        ipc_payload.insert("view".to_string(), json!(v));
    }
    if let Some(enc) = parsed_encoding {
        ipc_payload.insert("encoding".to_string(), json!(enc));
    }
    if let Some(mc) = common.max_chars {
        ipc_payload.insert("max_chars".to_string(), json!(mc));
    }

    let request = match parse_quick_outline_from_json(&Value::Object(ipc_payload.clone())) {
        Ok(req) => req,
        Err(err) => return Ok(CliOutcome::from_tool_output(err)),
    };
    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let runtime_cfg = common.runtime_config();
    if let Some(out) = try_forward_cli_ipc(
        "quick_outline",
        &mut ipc_payload,
        &base_cwd,
        &runtime_cfg,
        common.no_ipc,
    )
    .await
    {
        return Ok(out);
    }
    let out = run_quick_outline_request(request, &base_cwd, runtime_cfg).await;
    Ok(CliOutcome::from_tool_output(out))
}
