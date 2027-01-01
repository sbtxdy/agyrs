//! Request parsing and public `dep_graph` query entrypoints.

use super::{
    DEFAULT_DEP_GRAPH_DEPTH, DepDirection, DepGraphRequest, EXAMPLE_DEP_GRAPH, FALLBACK_ADVICE,
    MAX_DEP_GRAPH_PATHS, run_dep_graph_request,
};
use crate::workspace_io::reject_unknown_keys;
use agyrs_core::args::{
    PathListOptions, parse_path_list, parse_strict_optional_bool, parse_strict_optional_usize,
    with_validation_example,
};
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

pub fn parse_dep_graph_from_json(args: &Value) -> Result<DepGraphRequest, ToolOutput> {
    parse_args(args, EXAMPLE_DEP_GRAPH)
}

pub(crate) fn parse_args(args: &Value, example: &str) -> Result<DepGraphRequest, ToolOutput> {
    let missing_paths = || {
        ToolOutput::err(with_validation_example(
            &format!("Error: provide 1-{MAX_DEP_GRAPH_PATHS} file or directory paths in 'paths'."),
            example,
        ))
    };
    let obj = args.as_object().ok_or_else(missing_paths)?;

    const TOP_LEVEL_KEYS: &[&str] = &[
        "cwd",
        "paths",
        "direction",
        "depth",
        "detect_cycles",
        "include_external",
        "exclude_tests",
        "max_chars",
    ];
    reject_unknown_keys(obj, TOP_LEVEL_KEYS, "dep_graph")?;

    let raw_paths_val = obj.get("paths").ok_or_else(missing_paths)?;

    let path_opts = PathListOptions {
        tool_name: "dep_graph",
        example_json: example,
        fallback_advice: FALLBACK_ADVICE,
        max_items: MAX_DEP_GRAPH_PATHS,
        item_label: "path string",
    };
    let paths = match parse_path_list(raw_paths_val, &path_opts) {
        Ok(p) if !p.is_empty() => p,
        Ok(_) => {
            return Err(ToolOutput::err(with_validation_example(
                "Error: provide at least one file or directory path in 'paths'.",
                example,
            )));
        }
        Err(err) => return Err(ToolOutput::err(err)),
    };

    let direction = match obj.get("direction") {
        None | Some(Value::Null) => DepDirection::Both,
        Some(Value::String(s)) if s.trim().is_empty() => DepDirection::Both,
        Some(Value::String(s)) => s.parse::<DepDirection>().map_err(|()| {
            ToolOutput::err(with_validation_example(
                &format!(
                    "Error: invalid direction '{}'. Expected 'both', 'deps', or 'rdeps'.",
                    s.trim().to_ascii_lowercase()
                ),
                example,
            ))
        })?,
        Some(_) => {
            return Err(ToolOutput::err(with_validation_example(
                "Error: 'direction' must be 'both', 'deps', or 'rdeps'.",
                example,
            )));
        }
    };

    let depth = parse_strict_optional_usize(obj.get("depth"), "depth")
        .map_err(ToolOutput::err)?
        .unwrap_or(DEFAULT_DEP_GRAPH_DEPTH);
    let detect_cycles = parse_strict_optional_bool(obj.get("detect_cycles"), "detect_cycles")
        .map_err(ToolOutput::err)?
        .unwrap_or(true);
    let include_external =
        parse_strict_optional_bool(obj.get("include_external"), "include_external")
            .map_err(ToolOutput::err)?
            .unwrap_or(false);
    let exclude_tests = parse_strict_optional_bool(obj.get("exclude_tests"), "exclude_tests")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    let max_chars =
        crate::workspace_io::parse_max_chars(obj.get("max_chars")).map_err(ToolOutput::err)?;

    Ok(DepGraphRequest {
        paths,
        direction,
        depth,
        detect_cycles,
        include_external,
        exclude_tests,
        max_chars,
    })
}

pub async fn run_dep_graph(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let request = match parse_dep_graph_from_json(&args) {
        Ok(req) => req,
        Err(err) => return err,
    };
    run_dep_graph_request(request, base_cwd, config, ast_analyzer).await
}
