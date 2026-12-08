//! `agyrs refs` CLI subcommand adapter (`symbol_refs`).

use super::help::subcommand_help_text;
use super::options::{
    CliOutcome, CommonCliFlags, parse_inline_bool_flag, reject_inline_flag_value, resolve_cli_cwd,
    split_flag, take_int_flag, take_value, try_forward_request, unknown_option_error,
};
use agyrs_analyze::{
    DEFAULT_REFS_RESULTS, MAX_REFS_RESULTS, MIN_REFS_RESULTS, SymbolRefsRequest,
    parse_symbol_refs_from_json, run_symbol_refs_request,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

struct PreparedRefsCli {
    request: SymbolRefsRequest,
    base_cwd: PathBuf,
    runtime_cfg: agyrs_core::ToolRuntimeConfig,
    no_ipc: bool,
}

enum PrepareRefsOutcome {
    Ready(Box<PreparedRefsCli>),
    Immediate(CliOutcome),
}

async fn prepare_refs_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<PrepareRefsOutcome, CliOutcome> {
    let mut symbol: Option<String> = None;
    let mut def_file: Option<String> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut exclude_tests: Option<bool> = None;
    let mut include_imports: Option<bool> = None;
    let mut max_results: Option<usize> = None;
    let mut common = CommonCliFlags::new();
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        if after_double_dash {
            let arg = args[i].clone();
            if symbol.is_none() {
                symbol = Some(arg);
            } else {
                paths.push(arg);
            }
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
                return Ok(PrepareRefsOutcome::Immediate(CliOutcome::ok(
                    subcommand_help_text("refs").unwrap_or(""),
                )));
            }
            "--def-file" => def_file = Some(take_value(args, &mut i, inline_val, flag)?),
            "-p" | "--path" => paths.push(take_value(args, &mut i, inline_val, flag)?),
            "--exclude-tests" => exclude_tests = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--imports" => include_imports = Some(parse_inline_bool_flag(flag, inline_val)?),
            "--no-imports" => {
                reject_inline_flag_value(flag, inline_val)?;
                include_imports = Some(false);
            }
            "--max-results" => {
                max_results = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--max-results",
                    MIN_REFS_RESULTS,
                    MAX_REFS_RESULTS,
                )?);
            }
            _ if common.try_parse_flag(flag, inline_val, args, &mut i, true, true)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("refs", other));
            }
            pos => {
                if symbol.is_none() {
                    symbol = Some(pos.to_string());
                } else {
                    paths.push(pos.to_string());
                }
            }
        }
        i += 1;
    }

    let has_pos = symbol.is_some() || !paths.is_empty();
    let wants_json = common.json_file.is_some() || common.json_stdin;
    let (mut request, json_cwd) = if wants_json {
        if has_pos {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional symbol/paths with --json-file / --json-stdin.",
            ));
        }
        let (payload, json_cwd) = common
            .load_json_object(
                stdin_override,
                "refs",
                None,
                None,
                "Error: `refs` JSON input must be an object ({symbol,...}).",
            )
            .await?;
        common.raise_default_max_bytes_for_json_max_chars(&payload);
        let req = match parse_symbol_refs_from_json(&Value::Object(payload)) {
            Ok(req) => req,
            Err(err_out) => {
                return Ok(PrepareRefsOutcome::Immediate(CliOutcome::from_tool_output(
                    err_out,
                )));
            }
        };
        (req, json_cwd)
    } else {
        let Some(sym) = symbol else {
            return Err(CliOutcome::usage_err(
                "Error: provide a <SYMBOL> (or --json-file / --json-stdin). Run `agyrs refs --help`.",
            ));
        };
        (
            SymbolRefsRequest {
                symbol: sym,
                def_file: None,
                paths: Vec::new(),
                exclude_tests: false,
                include_imports: true,
                max_results: DEFAULT_REFS_RESULTS,
                max_chars: None,
            },
            None,
        )
    };

    if let Some(df) = def_file {
        request.def_file = Some(df);
    }
    if !paths.is_empty() {
        request.paths = paths;
    }
    if let Some(et) = exclude_tests {
        request.exclude_tests = et;
    }
    if let Some(ii) = include_imports {
        request.include_imports = ii;
    }
    if let Some(mr) = max_results {
        request.max_results = mr;
    }
    if let Some(mc) = common.max_chars {
        request.max_chars = Some(mc);
    }

    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let runtime_cfg = common.runtime_config();
    Ok(PrepareRefsOutcome::Ready(Box::new(PreparedRefsCli {
        request,
        base_cwd,
        runtime_cfg,
        no_ipc: common.no_ipc,
    })))
}

pub(crate) async fn run_refs_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let prepared = match prepare_refs_cli(args, stdin_override).await? {
        PrepareRefsOutcome::Immediate(out) => return Ok(out),
        PrepareRefsOutcome::Ready(p) => *p,
    };
    if let Some(out) = try_forward_request(
        "symbol_refs",
        &prepared.request,
        &prepared.base_cwd,
        &prepared.runtime_cfg,
        prepared.no_ipc,
    )
    .await
    {
        return Ok(out);
    }
    let out = run_symbol_refs_request(
        prepared.request,
        &prepared.base_cwd,
        prepared.runtime_cfg,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    Ok(CliOutcome::from_tool_output(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn refs_cli_parses_flags_and_json_overrides() {
        let dir = std::env::temp_dir().join(format!("agyrs-refs-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();

        let PrepareRefsOutcome::Ready(parsed) = prepare_refs_cli(
            &vec_s(&[
                "--cwd",
                &cwd,
                "--def-file",
                "src/lib.rs",
                "--exclude-tests",
                "--no-imports",
                "--max-results",
                "25",
                "-p",
                "crates",
                "Client::new",
            ]),
            None,
        )
        .await
        .expect("parse refs flags") else {
            panic!("expected Ready");
        };
        assert_eq!(parsed.request.symbol, "Client::new");
        assert_eq!(parsed.request.def_file.as_deref(), Some("src/lib.rs"));
        assert_eq!(parsed.request.paths, vec!["crates".to_string()]);
        assert!(parsed.request.exclude_tests);
        assert!(!parsed.request.include_imports);
        assert_eq!(parsed.request.max_results, 25);

        let PrepareRefsOutcome::Ready(json_override) = prepare_refs_cli(
            &vec_s(&["--cwd", &cwd, "--imports=false", "--json-stdin"]),
            Some(r#"{"symbol":"foo","include_imports":true}"#),
        )
        .await
        .expect("bool=false override") else {
            panic!("expected Ready");
        };
        assert_eq!(json_override.request.symbol, "foo");
        assert!(!json_override.request.include_imports);

        let err = prepare_refs_cli(&vec_s(&["--cwd", &cwd, "--no-imports=false", "foo"]), None)
            .await
            .err()
            .expect("reject --no-imports=false");
        assert_eq!(err.exit_code, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
