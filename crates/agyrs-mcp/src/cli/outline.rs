//! `agyrs outline` CLI subcommand adapter.

use super::help::subcommand_help_text;
use super::options::{
    CliOutcome, CommonCliFlags, parse_encoding_flag, parse_inline_bool_flag,
    reject_inline_flag_value, resolve_cli_cwd, split_flag, take_value, try_forward_cli_ipc,
    unknown_option_error,
};
use agyrs_outline::{
    QuickOutlineRequest, parse_quick_outline_from_json, run_quick_outline_request,
};
use serde_json::{Map, Value, json};
use std::path::PathBuf;

struct PreparedOutlineCli {
    request: QuickOutlineRequest,
    ipc_payload: Map<String, Value>,
    base_cwd: PathBuf,
    runtime_cfg: agyrs_core::ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareOutlineOutcome {
    Ready(Box<PreparedOutlineCli>),
    Immediate(CliOutcome),
}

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

async fn prepare_outline_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareOutlineOutcome, CliOutcome> {
    let mut paths: Vec<String> = Vec::new();
    let mut filter: Option<String> = None;
    let mut symbols: Vec<String> = Vec::new();
    let mut kinds: Vec<String> = Vec::new();
    let mut view: Option<String> = None;
    let mut exported_only: Option<bool> = None;
    let mut signatures: Option<bool> = None;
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
                return Ok(PrepareOutlineOutcome::Immediate(CliOutcome::ok(
                    subcommand_help_text("outline").unwrap_or(""),
                )));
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
            "-e" | "--exported" | "--exported-only" => {
                exported_only = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
            "--no-exported" => {
                reject_inline_flag_value(flag, inline_val)?;
                exported_only = Some(false);
            }
            "--signatures" => {
                signatures = Some(parse_inline_bool_flag(flag, inline_val)?);
            }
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
    if let Some(sig) = signatures {
        ipc_payload.insert("signatures".to_string(), json!(sig));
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
        Err(err) => {
            return Ok(PrepareOutlineOutcome::Immediate(
                CliOutcome::from_tool_output(err),
            ));
        }
    };
    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let runtime_cfg = common.runtime_config();
    Ok(PrepareOutlineOutcome::Ready(Box::new(PreparedOutlineCli {
        request,
        ipc_payload,
        base_cwd,
        runtime_cfg,
        no_ipc: common.no_ipc,
    })))
}

pub(crate) async fn run_outline_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut prepared = match prepare_outline_cli(args, stdin_override).await? {
        PrepareOutlineOutcome::Immediate(out) => return Ok(out),
        PrepareOutlineOutcome::Ready(p) => *p,
    };
    if let Some(out) = try_forward_cli_ipc(
        "quick_outline",
        &mut prepared.ipc_payload,
        &prepared.base_cwd,
        &prepared.runtime_cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }
    let out =
        run_quick_outline_request(prepared.request, &prepared.base_cwd, prepared.runtime_cfg).await;
    Ok(CliOutcome::from_tool_output(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn outline_cli_supports_bool_false_overrides_and_rejects_invalid_values() {
        let dir = std::env::temp_dir().join(format!("agyrs-outline-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareOutlineOutcome::Ready(disabled) = prepare_outline_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--exported=false",
                "--signatures=false",
                "--json-stdin",
            ]),
            Some(r#"{"paths":["src"],"exported_only":true,"signatures":true}"#),
        )
        .await
        .expect("outline bool=false must override JSON") else {
            panic!("expected Ready");
        };
        assert_eq!(disabled.request.exported_only, Some(false));
        assert_eq!(disabled.request.mode, None);
        assert_eq!(
            disabled.ipc_payload.get("exported_only"),
            Some(&json!(false))
        );
        assert_eq!(disabled.ipc_payload.get("signatures"), Some(&json!(false)));

        let PrepareOutlineOutcome::Ready(enabled) = prepare_outline_cli(
            &vec_s(&["--cwd", &cwd, "-e=1", "--signatures=true", "src"]),
            None,
        )
        .await
        .expect("outline bool=true must enable flags") else {
            panic!("expected Ready");
        };
        assert_eq!(enabled.request.exported_only, Some(true));
        assert!(enabled.request.mode.is_some());

        for bad in [
            "--no-exported=false",
            "--exported=maybe",
            "--signatures=maybe",
        ] {
            let err = prepare_outline_cli(&vec_s(&["--cwd", &cwd, bad, "src"]), None)
                .await
                .err()
                .unwrap_or_else(|| panic!("expected usage error for {bad}"));
            assert_eq!(err.exit_code, 2, "flag={bad}, stderr={}", err.stderr);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
