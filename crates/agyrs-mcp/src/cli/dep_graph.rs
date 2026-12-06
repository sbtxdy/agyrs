//! `agyrs dep-graph` CLI subcommand adapter.

use super::help::subcommand_help_text;
use super::options::{
    CliOutcome, CommonCliFlags, insert_opt, resolve_cli_cwd, split_flag, take_enum_flag,
    take_int_flag, try_forward_cli_ipc, unknown_option_error,
};
use agyrs_analyze::{
    DEFAULT_DEP_GRAPH_DEPTH, DepDirection, DepGraphRequest, MAX_DEP_GRAPH_DEPTH,
    MIN_DEP_GRAPH_DEPTH, parse_dep_graph_from_json, run_dep_graph_request,
};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::{Map, Value, json};
use std::sync::Arc;

pub(crate) async fn run_dep_graph_cli(
    args: &[String],
    stdin_override: Option<&str>,
) -> Result<CliOutcome, CliOutcome> {
    let mut paths: Vec<String> = Vec::new();
    let mut direction: Option<DepDirection> = None;
    let mut depth: Option<usize> = None;
    let mut detect_cycles: Option<bool> = None;
    let mut include_external = false;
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
                    subcommand_help_text("dep-graph").unwrap_or(""),
                ));
            }
            "-d" | "--direction" => {
                direction = Some(take_enum_flag(
                    args,
                    &mut i,
                    inline_val,
                    flag,
                    "direction",
                    "both, deps, rdeps",
                )?);
            }
            "--depth" => {
                depth = Some(take_int_flag(
                    args,
                    &mut i,
                    inline_val,
                    "--depth",
                    MIN_DEP_GRAPH_DEPTH,
                    MAX_DEP_GRAPH_DEPTH,
                )?);
            }
            "--no-cycles" => detect_cycles = Some(false),
            "--cycles" => detect_cycles = Some(true),
            "--external" | "--include-external" => include_external = true,
            _ if common.try_parse_flag(flag, inline_val, args, &mut i, true, true)? => {}
            other if other.starts_with('-') => {
                return Err(unknown_option_error("dep-graph", other));
            }
            pos => paths.push(pos.to_string()),
        }
        i += 1;
    }

    let (mut request, json_cwd) = if common.wants_json(!paths.is_empty(), stdin_override) {
        if !paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: do not mix positional file paths with --json-file / --json-stdin.",
            ));
        }
        let (payload, json_cwd) = common
            .load_json_object(
                stdin_override,
                "dep-graph",
                Some("paths"),
                None,
                "Error: `dep-graph` JSON input must be an object ({paths,...}) or array of paths.",
            )
            .await?;
        common.raise_default_max_bytes_for_json_max_chars(&payload);
        let req = match parse_dep_graph_from_json(&Value::Object(payload)) {
            Ok(req) => req,
            Err(err_out) => return Ok(CliOutcome::from_tool_output(err_out)),
        };
        (req, json_cwd)
    } else {
        if paths.is_empty() {
            return Err(CliOutcome::usage_err(
                "Error: provide at least one file or directory path (or --json-file / --json-stdin). Run `agyrs dep-graph --help`.",
            ));
        }
        (
            DepGraphRequest {
                paths,
                direction: DepDirection::Both,
                depth: DEFAULT_DEP_GRAPH_DEPTH,
                detect_cycles: true,
                include_external: false,
                max_chars: None,
            },
            None,
        )
    };

    if let Some(dir) = direction {
        request.direction = dir;
    }
    if let Some(d) = depth {
        request.depth = d;
    }
    if let Some(dc) = detect_cycles {
        request.detect_cycles = dc;
    }
    if include_external {
        request.include_external = true;
    }
    if let Some(mc) = common.max_chars {
        request.max_chars = Some(mc);
    }

    let base_cwd = resolve_cli_cwd(common.cwd.as_deref(), json_cwd.as_deref())?;
    let runtime_cfg = common.runtime_config();
    if !common.no_ipc {
        let dir_str = match request.direction {
            DepDirection::Both => "both",
            DepDirection::Deps => "deps",
            DepDirection::Rdeps => "rdeps",
        };
        let mut ipc_args = Map::from_iter([
            ("paths".to_string(), json!(request.paths)),
            ("direction".to_string(), json!(dir_str)),
            ("depth".to_string(), json!(request.depth)),
            ("detect_cycles".to_string(), json!(request.detect_cycles)),
            (
                "include_external".to_string(),
                json!(request.include_external),
            ),
        ]);
        insert_opt(&mut ipc_args, "max_chars", request.max_chars);
        if let Some(out) = try_forward_cli_ipc(
            "dep_graph",
            &mut ipc_args,
            &base_cwd,
            &runtime_cfg,
            common.no_ipc,
        )
        .await
        {
            return Ok(out);
        }
    }
    let out = run_dep_graph_request(
        request,
        &base_cwd,
        runtime_cfg,
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    Ok(CliOutcome::from_tool_output(out))
}
