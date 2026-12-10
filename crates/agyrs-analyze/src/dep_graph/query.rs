//! Request parsing and public `dep_graph` query entrypoints (including structured MCP App snapshots).

use super::{
    DEFAULT_DEP_GRAPH_DEPTH, DepDirection, DepGraphRequest, EXAMPLE_DEP_GRAPH, FALLBACK_ADVICE,
    MAX_DEP_GRAPH_PATHS, run_dep_graph_request_with_ui,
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
    let Some(obj) = args.as_object() else {
        return Err(ToolOutput::err(with_validation_example(
            "Error: provide 1-20 file or directory paths in 'paths'.",
            EXAMPLE_DEP_GRAPH,
        )));
    };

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

    let Some(raw_paths_val) = obj.get("paths") else {
        return Err(ToolOutput::err(with_validation_example(
            "Error: provide 1-20 file or directory paths in 'paths'.",
            EXAMPLE_DEP_GRAPH,
        )));
    };

    let path_opts = PathListOptions {
        tool_name: "dep_graph",
        example_json: EXAMPLE_DEP_GRAPH,
        fallback_advice: FALLBACK_ADVICE,
        max_items: MAX_DEP_GRAPH_PATHS,
        item_label: "path string",
    };
    let paths = match parse_path_list(raw_paths_val, &path_opts) {
        Ok(p) if !p.is_empty() => p,
        Ok(_) => {
            return Err(ToolOutput::err(with_validation_example(
                "Error: provide at least one file or directory path in 'paths'.",
                EXAMPLE_DEP_GRAPH,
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
                EXAMPLE_DEP_GRAPH,
            ))
        })?,
        Some(_) => {
            return Err(ToolOutput::err(with_validation_example(
                "Error: 'direction' must be 'both', 'deps', or 'rdeps'.",
                EXAMPLE_DEP_GRAPH,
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
        parse_strict_optional_usize(obj.get("max_chars"), "max_chars").map_err(ToolOutput::err)?;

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
    run_dep_graph_request_with_ui(request, base_cwd, config, ast_analyzer, false).await
}

/// Structured `dep_graph` query for the MCP Apps workbench (defaults missing `paths` to `["."]`).
pub async fn query_dep_graph_structured(
    mut args: Value,
    base_cwd: &Path,
    mut config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    if let Some(obj) = args.as_object_mut() {
        let missing_or_empty = match obj.get("paths") {
            None | Some(Value::Null) => true,
            Some(Value::Array(arr)) => arr.is_empty(),
            _ => false,
        };
        if missing_or_empty {
            obj.insert("paths".to_string(), serde_json::json!(["."]));
        }
    } else if args.is_null() {
        args = serde_json::json!({ "paths": ["."] });
    }
    if config.inline_max_bytes < 48_000 {
        config.inline_max_bytes = 48_000;
    }
    config.spill_enabled = false;
    let request = match parse_dep_graph_from_json(&args) {
        Ok(req) => req,
        Err(err) => return err,
    };
    run_dep_graph_request_with_ui(request, base_cwd, config, ast_analyzer, true).await
}
