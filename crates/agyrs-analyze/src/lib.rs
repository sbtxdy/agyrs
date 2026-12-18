//! High-level static code analysis tools.

mod affected_tests;
pub mod arguments;
mod dep_graph;
mod diff_impact;
mod dispatch;
mod identity;
pub mod inspection;
mod output;
mod pack;
mod refs;
mod repo_map;
mod symbol_query;
mod task_context;
mod test_source;
pub mod trace;
mod workspace_io;

#[cfg(test)]
#[path = "../../../tests/isolated_plugin_data.rs"]
mod isolated_plugin_data;

#[cfg(test)]
mod tests;

pub use dep_graph::{
    DEFAULT_DEP_GRAPH_DEPTH, DepDirection, DepGraphRequest, MAX_DEP_GRAPH_DEPTH,
    MAX_DEP_GRAPH_PATHS, MIN_DEP_GRAPH_DEPTH, parse_dep_graph_from_json, run_dep_graph,
    run_dep_graph_request,
};
pub use diff_impact::{
    DEFAULT_CALLERS_PER_SYMBOL, DiffImpactRequest, MAX_CALLERS_PER_SYMBOL, MAX_DIFF_IMPACT_PATHS,
    MIN_CALLERS_PER_SYMBOL, WorktreeEvidence, capture_worktree_evidence,
    parse_diff_impact_from_json, run_diff_impact, run_diff_impact_request,
};
pub use dispatch::STATIC_ANALYZE_ACTIONS;
pub use pack::{
    DEFAULT_PACK_FILES, MAX_PACK_FILES, MAX_PACK_GLOBS, MAX_PACK_PATHS, MIN_PACK_FILES,
    PackCompressMode, PackRequest, parse_pack_compress_mode, parse_pack_from_json,
    run_pack_context, run_pack_context_request, with_pack_reads,
};
pub use refs::{
    DEFAULT_REFS_RESULTS, MAX_REFS_PATHS, MAX_REFS_RESULTS, MIN_REFS_RESULTS, SymbolRefsRequest,
    parse_symbol_refs_from_json, run_symbol_refs, run_symbol_refs_request,
};
pub use repo_map::{
    DEFAULT_REPO_MAP_FILES, MAX_REPO_MAP_FILES, MAX_REPO_MAP_PATHS, MIN_REPO_MAP_FILES,
    RepoMapMode, RepoMapRequest, parse_repo_map_from_json, parse_repo_map_mode, run_repo_map,
    run_repo_map_request,
};

/// Typed parameters for `affected_tests` (`agyrs affected-tests`).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AffectedTestsRequest {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    pub staged: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub history_impact: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
}

/// Parses an `affected_tests` JSON object into [`AffectedTestsRequest`].
pub fn parse_affected_tests_from_json(
    args: &serde_json::Value,
) -> Result<AffectedTestsRequest, agyrs_core::ToolOutput> {
    let empty = serde_json::Map::new();
    let obj = match args {
        serde_json::Value::Object(map) => map,
        serde_json::Value::Null => &empty,
        _ => {
            return Err(agyrs_core::ToolOutput::err(
                "Error: 'affected_tests' arguments must be a JSON object.",
            ));
        }
    };
    const KEYS: &[&str] = &[
        "cwd",
        "paths",
        "base",
        "staged",
        "history_impact",
        "max_chars",
    ];
    workspace_io::reject_unknown_keys(obj, KEYS, "affected_tests")?;
    let staged = agyrs_core::args::parse_strict_optional_bool(obj.get("staged"), "staged")
        .map_err(agyrs_core::ToolOutput::err)?
        .unwrap_or(false);
    let history_impact =
        agyrs_core::args::parse_strict_optional_bool(obj.get("history_impact"), "history_impact")
            .map_err(agyrs_core::ToolOutput::err)?
            .unwrap_or(false);
    let max_chars =
        agyrs_core::args::parse_strict_optional_usize(obj.get("max_chars"), "max_chars")
            .map_err(agyrs_core::ToolOutput::err)?;
    let base = match obj.get("base") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => (!s.trim().is_empty()).then(|| s.clone()),
        Some(_) => {
            return Err(agyrs_core::ToolOutput::err(
                "Error: 'base' must be a git ref or range string.",
            ));
        }
    };
    let paths = match obj.get("paths") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(raw) => {
            let opts = agyrs_core::args::PathListOptions {
                tool_name: "affected_tests",
                example_json: r#"{"paths":["src/lib.rs"]}"#,
                fallback_advice: "supply file paths or a valid git diff scope.",
                max_items: diff_impact::MAX_DIFF_IMPACT_PATHS,
                item_label: "path string",
            };
            agyrs_core::args::parse_path_list(raw, &opts).map_err(agyrs_core::ToolOutput::err)?
        }
    };
    Ok(AffectedTestsRequest {
        paths,
        base,
        staged,
        history_impact,
        max_chars,
    })
}

#[cfg(test)]
/// Query explicit paths without Git, or reuse diff analysis to select the changed paths.
pub(crate) async fn run_affected_tests(
    paths: Vec<String>,
    base: Option<String>,
    cwd: &std::path::Path,
    config: agyrs_core::ToolRuntimeConfig,
    analyzer: std::sync::Arc<dyn agyrs_core::AstAnalyzer>,
) -> agyrs_core::ToolOutput {
    run_affected_tests_request(paths, base, false, cwd, config, analyzer).await
}

#[cfg(test)]
/// Query explicit paths without Git, or reuse diff analysis (including `staged`) to select changed paths.
pub(crate) async fn run_affected_tests_request(
    paths: Vec<String>,
    base: Option<String>,
    staged: bool,
    cwd: &std::path::Path,
    config: agyrs_core::ToolRuntimeConfig,
    analyzer: std::sync::Arc<dyn agyrs_core::AstAnalyzer>,
) -> agyrs_core::ToolOutput {
    run_affected_tests_request_with_budget(
        AffectedTestsRequest {
            paths,
            base,
            staged,
            history_impact: false,
            max_chars: None,
        },
        cwd,
        config,
        analyzer,
    )
    .await
}

/// Executes [`AffectedTestsRequest`] including explicit `max_chars` budget overrides.
pub async fn run_affected_tests_request_with_budget(
    request: AffectedTestsRequest,
    cwd: &std::path::Path,
    config: agyrs_core::ToolRuntimeConfig,
    analyzer: std::sync::Arc<dyn agyrs_core::AstAnalyzer>,
) -> agyrs_core::ToolOutput {
    let AffectedTestsRequest {
        paths,
        base,
        staged,
        history_impact,
        max_chars,
    } = request;
    if paths.is_empty() || base.is_some() || staged {
        return diff_impact::run_diff_analysis(
            DiffImpactRequest {
                paths,
                base,
                staged,
                with_tests: true,
                with_callers: false,
                max_chars,
                ..DiffImpactRequest::default()
            },
            cwd,
            config,
            analyzer,
            true,
            history_impact,
        )
        .await;
    }
    affected_tests::for_paths(
        paths,
        diff_impact::MAX_DIFF_IMPACT_PATHS,
        max_chars,
        history_impact,
        cwd,
        config,
        analyzer,
    )
    .await
}

/// Unified `analyze` action entrypoint with optional large-result spill.
pub async fn run_analyze(
    args: serde_json::Value,
    cwd: &std::path::Path,
    cfg: agyrs_core::ToolRuntimeConfig,
    analyzer: std::sync::Arc<dyn agyrs_core::AstAnalyzer>,
) -> agyrs_core::ToolOutput {
    dispatch::execute_analyze(args, cwd, cfg, analyzer).await
}

/// JSON-dispatched entrypoint for `affected_tests` (used by resident IPC forwarding).
pub async fn run_affected_tests_json(
    args: serde_json::Value,
    cwd: &std::path::Path,
    config: agyrs_core::ToolRuntimeConfig,
    analyzer: std::sync::Arc<dyn agyrs_core::AstAnalyzer>,
) -> agyrs_core::ToolOutput {
    let request = match parse_affected_tests_from_json(&args) {
        Ok(req) => req,
        Err(err_out) => return err_out,
    };
    run_affected_tests_request_with_budget(request, cwd, config, analyzer).await
}
