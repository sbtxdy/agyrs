//! `agyrs outline` CLI subcommand adapter.

use super::clap_args::{
    CommonMaxCharsArgs, parse_cli_bool, parse_subcommand_args, resolve_negatable_bool,
};
use super::help::subcommand_help_text;
use super::options::{CliOutcome, parse_encoding_flag, resolve_cli_cwd, try_forward_cli_ipc};
use agyrs_outline::{
    QuickOutlineRequest, parse_quick_outline_from_json, run_quick_outline_request,
};
use clap::Parser;
use serde_json::{Map, Value, json};
use std::path::PathBuf;

#[derive(Debug, Parser)]
pub(super) struct OutlineCliArgs {
    #[arg(short = 'f', long, allow_hyphen_values = true)]
    filter: Option<String>,
    #[arg(short = 's', long = "symbol", alias = "symbols")]
    symbol_args: Vec<String>,
    #[arg(short = 'k', long = "kinds", alias = "type")]
    kind_args: Vec<String>,
    #[arg(long)]
    view: Option<String>,
    #[arg(
        short = 'e',
        long = "exported",
        alias = "exported-only",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    exported: Option<bool>,
    #[arg(long, overrides_with = "exported")]
    no_exported: bool,
    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = parse_cli_bool
    )]
    signatures: Option<bool>,
    #[arg(long)]
    encoding: Option<String>,
    #[command(flatten)]
    common: CommonMaxCharsArgs,
    paths: Vec<String>,
}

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
    let Some(cli) = parse_subcommand_args::<OutlineCliArgs>("outline", args)? else {
        return Ok(PrepareOutlineOutcome::Immediate(CliOutcome::ok(
            subcommand_help_text("outline").unwrap_or(""),
        )));
    };

    let mut symbols = Vec::new();
    for raw in &cli.symbol_args {
        push_csv_items(
            &mut symbols,
            raw,
            "--symbol",
            "symbol name",
            "Session::dispatch,main",
        )?;
    }
    let mut kinds = Vec::new();
    for raw in &cli.kind_args {
        push_csv_items(&mut kinds, raw, "--kinds", "symbol kind", "struct,enum,fn")?;
    }
    let view = match cli.view.as_deref() {
        None => None,
        Some(raw) => {
            let normalized = raw.trim().to_ascii_lowercase();
            if !matches!(normalized.as_str(), "auto" | "names" | "standard") {
                return Err(CliOutcome::usage_err(format!(
                    "Error: invalid --view '{raw}'. Expected: auto, names, standard."
                )));
            }
            Some(normalized)
        }
    };
    let parsed_encoding = match cli.encoding.as_deref() {
        None => None,
        Some(raw) => Some(parse_encoding_flag(raw)?.1),
    };
    let exported_only = resolve_negatable_bool(cli.exported, cli.no_exported);
    let mut common = cli.common.into_common_flags();

    let (mut ipc_payload, json_cwd) = if common.wants_json(!cli.paths.is_empty(), stdin_override) {
        if !cli.paths.is_empty() {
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
        if cli.paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: provide at least one file path or directory (or --json-file / --json-stdin). Run `agyrs outline --help`.",
            ));
        }
        let mut map = Map::new();
        map.insert("paths".to_string(), json!(cli.paths));
        (map, None)
    };

    if let Some(f) = cli.filter {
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
    if let Some(sig) = cli.signatures {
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
