//! `pack_context` (`agyrs pack`): pure read-only module/diff/dependency context packing.

pub(crate) mod collect;
pub(crate) mod format;
mod reads;
mod wire;

pub use reads::with_pack_reads;

pub use collect::PackCompressMode;

use crate::dep_graph::{
    MAX_DEP_GRAPH_DEPTH, MIN_DEP_GRAPH_DEPTH, detect_dep_graph_root, infer_dep_graph_probe_start,
};
use crate::diff_impact::git::{
    list_changed_repo_files, parse_optional_diff, resolve_repo_root, validate_base_and_staged_spec,
};
use crate::workspace_io::{
    compute_analyze_budget, reject_unknown_keys, resolve_canonical_paths, validate_checked_cwd,
    validate_request_paths,
};
use agyrs_core::args::{
    PathListOptions, parse_named_path_list, parse_path_list, parse_strict_optional_bool,
    parse_strict_optional_usize, with_validation_example,
};
use agyrs_core::paths::rel_posix_under;
use agyrs_core::rayon_bridge::spawn_rayon;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use collect::{CollectPackArgs, collect_and_pack_files, compile_glob_set};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

pub const EXAMPLE_PACK_CONTEXT: &str =
    r#"{"cwd":"C:\\path\\to\\repo","paths":["src/api"],"from_deps":1,"compress":"deps"}"#;
pub const MAX_PACK_PATHS: usize = 20;
pub const MAX_PACK_GLOBS: usize = 20;
pub const MIN_PACK_FILES: usize = 1;
pub const MAX_PACK_FILES: usize = 200;
pub const DEFAULT_PACK_FILES: usize = 60;

#[derive(Debug, Clone, serde::Serialize)]
pub struct PackRequest {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub diff: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub staged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_deps: Option<usize>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub include_rdeps: bool,
    pub compress: PackCompressMode,
    pub line_numbers: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub exclude_tests: bool,
    pub max_files: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
}

impl Default for PackRequest {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            include: Vec::new(),
            exclude: Vec::new(),
            diff: false,
            base: None,
            staged: false,
            from_deps: None,
            include_rdeps: false,
            compress: PackCompressMode::None,
            line_numbers: true,
            exclude_tests: false,
            max_files: DEFAULT_PACK_FILES,
            max_chars: None,
        }
    }
}

pub fn parse_pack_compress_mode(raw: &str) -> Result<PackCompressMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(PackCompressMode::None),
        "deps" => Ok(PackCompressMode::Deps),
        "skeleton" => Ok(PackCompressMode::Skeleton),
        other => Err(format!(
            "Error: invalid compress mode '{other}' for 'pack_context' (expected 'none', 'deps', or 'skeleton')."
        )),
    }
}

pub fn parse_pack_from_json(args: &Value) -> Result<PackRequest, ToolOutput> {
    parse_pack_args(args, EXAMPLE_PACK_CONTEXT)
}

fn parse_pack_args(args: &Value, example: &str) -> Result<PackRequest, ToolOutput> {
    let Value::Object(obj) = args else {
        return Err(ToolOutput::err(with_validation_example(
            "Error: 'pack_context' arguments must be a JSON object.",
            example,
        )));
    };

    const TOP_LEVEL_KEYS: &[&str] = &[
        "cwd",
        "paths",
        "include",
        "exclude",
        "diff",
        "base",
        "staged",
        "from_deps",
        "include_rdeps",
        "compress",
        "line_numbers",
        "exclude_tests",
        "max_files",
        "max_chars",
    ];
    reject_unknown_keys(obj, TOP_LEVEL_KEYS, "pack_context")?;

    let paths = match obj.get("paths") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => parse_path_list(
            raw,
            &PathListOptions {
                tool_name: "pack_context",
                example_json: example,
                fallback_advice: "supply file or directory paths.",
                max_items: MAX_PACK_PATHS,
                item_label: "path string",
            },
        )
        .map_err(ToolOutput::err)?,
    };
    let include = match obj.get("include") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => parse_named_path_list(
            raw,
            "include",
            &PathListOptions {
                tool_name: "pack_context",
                example_json: example,
                fallback_advice: "supply include glob patterns.",
                max_items: MAX_PACK_GLOBS,
                item_label: "include glob",
            },
        )
        .map_err(ToolOutput::err)?,
    };
    let exclude = match obj.get("exclude") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw) => parse_named_path_list(
            raw,
            "exclude",
            &PathListOptions {
                tool_name: "pack_context",
                example_json: example,
                fallback_advice: "supply exclude glob patterns.",
                max_items: MAX_PACK_GLOBS,
                item_label: "exclude glob",
            },
        )
        .map_err(ToolOutput::err)?,
    };
    let (diff, base, staged) = parse_optional_diff(obj).map_err(ToolOutput::err)?;
    let from_deps =
        parse_strict_optional_usize(obj.get("from_deps"), "from_deps").map_err(ToolOutput::err)?;
    let include_rdeps = parse_strict_optional_bool(obj.get("include_rdeps"), "include_rdeps")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    let compress = match obj.get("compress") {
        None | Some(Value::Null) => PackCompressMode::None,
        Some(Value::String(s)) => parse_pack_compress_mode(s).map_err(ToolOutput::err)?,
        Some(_) => {
            return Err(ToolOutput::err(
                "Error: 'compress' must be 'none', 'deps', or 'skeleton'.",
            ));
        }
    };
    let line_numbers = parse_strict_optional_bool(obj.get("line_numbers"), "line_numbers")
        .map_err(ToolOutput::err)?
        .unwrap_or(true);
    let exclude_tests = parse_strict_optional_bool(obj.get("exclude_tests"), "exclude_tests")
        .map_err(ToolOutput::err)?
        .unwrap_or(false);
    let max_files = parse_strict_optional_usize(obj.get("max_files"), "max_files")
        .map_err(ToolOutput::err)?
        .unwrap_or(DEFAULT_PACK_FILES);
    let max_chars =
        crate::workspace_io::parse_max_chars(obj.get("max_chars")).map_err(ToolOutput::err)?;

    Ok(PackRequest {
        paths,
        include,
        exclude,
        diff,
        base,
        staged,
        from_deps,
        include_rdeps,
        compress,
        line_numbers,
        exclude_tests,
        max_files,
        max_chars,
    })
}

pub async fn run_pack_context_request(
    request: PackRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    run_request(request, base_cwd, config, ast_analyzer, false).await
}

pub(super) async fn run_analyze_pack(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let request = match parse_pack_args(&args, crate::arguments::PACK_EXAMPLE) {
        Ok(req) => req,
        Err(err) => return err,
    };
    run_request(request, base_cwd, config, ast_analyzer, true).await
}

async fn run_request(
    request: PackRequest,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
    analyze: bool,
) -> ToolOutput {
    let example = if analyze {
        crate::arguments::PACK_EXAMPLE
    } else {
        EXAMPLE_PACK_CONTEXT
    };
    let raw_paths = match validate_request_paths(&request.paths, MAX_PACK_PATHS, example, false) {
        Ok(p) => p,
        Err(err) => return err,
    };
    let want_diff = request.diff || request.base.is_some() || request.staged;
    if raw_paths.is_empty() && request.include.is_empty() && !want_diff {
        return ToolOutput::err(with_validation_example(
            "Error: provide target paths, 'include' globs, or diff/base/staged.",
            example,
        ));
    }
    if want_diff
        && let Err(msg) = validate_base_and_staged_spec(request.base.as_deref(), request.staged)
    {
        return ToolOutput::err(msg);
    }

    let include_globs = match compile_glob_set(&request.include, "include") {
        Ok(set) => set,
        Err(msg) => return ToolOutput::err(msg),
    };
    let exclude_globs = match compile_glob_set(&request.exclude, "exclude") {
        Ok(set) => set,
        Err(msg) => return ToolOutput::err(msg),
    };

    let (budget, deadline) = compute_analyze_budget(&config, request.max_chars);
    let max_files = request.max_files.clamp(MIN_PACK_FILES, MAX_PACK_FILES);
    let from_deps = request
        .from_deps
        .map(|d| d.clamp(MIN_DEP_GRAPH_DEPTH, MAX_DEP_GRAPH_DEPTH));
    let validated_cwd = match validate_checked_cwd(base_cwd) {
        Ok(dir) => dir,
        Err(err) => return err,
    };

    let resolved_paths = match resolve_canonical_paths(&raw_paths, &validated_cwd) {
        Ok(paths) => paths,
        Err(err) => return ToolOutput::err(err),
    };
    let probe_start = infer_dep_graph_probe_start(&validated_cwd, &raw_paths, &resolved_paths);
    let root = detect_dep_graph_root(&probe_start, &resolved_paths);

    let mut target_dirs = Vec::new();
    let mut target_files = Vec::new();
    for (raw, abs) in raw_paths.iter().zip(resolved_paths) {
        let Ok(meta) = std::fs::metadata(&abs) else {
            return ToolOutput::err(format!("Error: path does not exist: {raw}"));
        };
        let Some(rel) = rel_posix_under(&root, &abs) else {
            return ToolOutput::err(format!(
                "Error: path '{raw}' is outside workspace root ({}).",
                root.display()
            ));
        };
        if meta.is_dir() {
            target_dirs.push(rel);
        } else if meta.is_file() {
            target_files.push(rel);
        } else {
            return ToolOutput::err(format!(
                "Error: path is not a regular file or directory: {raw}"
            ));
        }
    }

    let mut git_diff_files = Vec::new();
    let mut git_incomplete = false;
    if want_diff {
        let git_root = match resolve_repo_root(&root, deadline).await {
            Ok(gr) => gr,
            Err(err) => return ToolOutput::err(err),
        };
        let changed = match list_changed_repo_files(
            &git_root,
            request.base.as_deref(),
            request.staged,
            deadline,
        )
        .await
        {
            Ok(files) => files,
            Err(err) => return ToolOutput::err(err),
        };
        git_incomplete = changed.incomplete_reason.is_some();
        for rel in changed.files {
            let abs = git_root.join(&rel);
            if let Some(in_root) = rel_posix_under(&root, &abs) {
                git_diff_files.push(in_root);
            }
        }
    }

    let workspace_engine = config.workspace_engine;
    let compress = request.compress;
    let line_numbers = request.line_numbers;
    let exclude_tests = request.exclude_tests;
    let include_rdeps = request.include_rdeps;

    let observe = reads::enabled();
    let result = spawn_rayon(move || {
        let result = collect_and_pack_files(CollectPackArgs {
            root: &root,
            target_dirs: &target_dirs,
            target_files: &target_files,
            git_diff_files: &git_diff_files,
            want_diff,
            git_incomplete,
            include_globs: include_globs.as_ref(),
            exclude_globs: exclude_globs.as_ref(),
            from_deps,
            include_rdeps,
            compress,
            line_numbers,
            exclude_tests,
            max_files,
            ast_analyzer: ast_analyzer.as_ref(),
            workspace_engine,
            deadline,
        });
        let (output, offsets) = if analyze || observe {
            wire::render(&result, &request, &validated_cwd, config, budget, analyze)
        } else {
            let (report, offsets) = format::render(&result, compress, budget, false);
            (report.into_output(), offsets)
        };
        let bodies = if observe {
            offsets
                .into_iter()
                .map(|block| {
                    let file = &result.files[block.index];
                    reads::Body {
                        path: root.join(&file.rel_path),
                        start: block.start,
                        lines: block.lines,
                        rendered: file.body.clone(),
                        numbered: line_numbers,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        (output, bodies)
    })
    .await;
    let Some((output, bodies)) = result else {
        return ToolOutput::err("Internal error: pack_context worker panicked.");
    };
    reads::stage(bodies);
    output
}

pub async fn run_pack_context(
    args: Value,
    base_cwd: &Path,
    config: ToolRuntimeConfig,
    ast_analyzer: Arc<dyn AstAnalyzer>,
) -> ToolOutput {
    let request = match parse_pack_from_json(&args) {
        Ok(req) => req,
        Err(err) => return err,
    };
    run_pack_context_request(request, base_cwd, config, ast_analyzer).await
}
