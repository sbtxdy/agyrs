use crate::edit_services::EditServices;
use crate::protocol::{RegisteredTool, ToolCallOverrides};
use crate::roots::extract_abs_targets_for_tool;
use crate::schema::{s_str, tool_annotations, tool_annotations_with_open_world};
use agyrs_analyze::{
    MAX_CALLERS_PER_SYMBOL, MAX_DEP_GRAPH_DEPTH, MAX_PACK_FILES, MAX_REFS_RESULTS,
    MAX_REPO_MAP_FILES, MIN_CALLERS_PER_SYMBOL, MIN_DEP_GRAPH_DEPTH, MIN_PACK_FILES,
    MIN_REFS_RESULTS, MIN_REPO_MAP_FILES, run_affected_tests_json, run_analyze, run_dep_graph,
    run_diff_impact, run_pack_context, run_repo_map, run_symbol_refs,
};
use agyrs_core::limits::{
    DEFAULT_OUTLINE_MIN_MAX_CHARS, DEFAULT_SEARCH_MIN_MAX_CHARS, DEFAULT_VERIFY_MAX_CHARS,
    DEFAULT_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS, MCP_CALL_BUDGET_SEC, MIN_VERIFY_MAX_CHARS,
    MIN_VERIFY_TIMEOUT_MS, compute_default_max_chars, compute_max_verify_chars_upper,
    resolve_inline_max_bytes,
};
use agyrs_core::paths::resolve_tool_cwd;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_edits::MAX_EDITS_PER_CALL;
use agyrs_outline::{
    MAX_DIR_OUTLINE_FILES, MAX_OUTLINES, MAX_SLICE_CONTEXT_LINES, MAX_SLICE_RADIUS,
    MAX_SYMBOLS_FILTER, TreeSitterAstAnalyzer, run_quick_outline_with_budget,
};
use agyrs_search::{
    DEFAULT_MAX_RESULTS, MAX_CONTEXT_LINES, MAX_MAX_DEPTH, MAX_MAX_LINE_CHARS, MAX_MAX_RESULTS,
    MAX_QUERIES_PER_CALL, MIN_MAX_DEPTH, MIN_MAX_LINE_CHARS, MIN_MAX_RESULTS,
    run_batch_search_with_cancel,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

struct DispatchContext {
    analyzer: Arc<dyn AstAnalyzer>,
    edits: EditServices,
    include_verification: bool,
    call: ToolCallOverrides,
}

/// Single source of truth for registered MCP tools, their schema builders, and CLI mappings.
pub struct ToolSpec {
    pub name: &'static str,
    pub cli_subcommand: &'static str,
    pub read_only: bool,
    pub build_definition: fn(usize) -> Value,
    pub extract_absolute_targets: fn(&Map<String, Value>) -> Option<Vec<PathBuf>>,
}
/// Metadata for CLI-only code tools that still reuse a resident MCP session over local IPC.
pub struct IpcCodeToolSpec {
    pub name: &'static str,
    pub cli_subcommand: &'static str,
    pub extract_absolute_targets: fn(&Map<String, Value>) -> Option<Vec<PathBuf>>,
}

impl ToolSpec {
    /// Builds the tool definition adjusted for whether external command execution (`verify`) is enabled.
    pub fn build_definition_for(
        &self,
        inline_max_bytes: usize,
        command_execution_allowed: bool,
    ) -> Value {
        let mut def = (self.build_definition)(inline_max_bytes);
        if matches!(self.name, "apply_edits" | "rename_symbol") {
            def["annotations"]["openWorldHint"] = Value::Bool(command_execution_allowed);
            if !command_execution_allowed {
                if self.name == "apply_edits" {
                    def["description"] = json!(format!(
                        "Atomic CAS on one snapshot, disjoint hunks[] and symbol edits or patch. {inline_max_bytes}B max."
                    ));
                }
                def["inputSchema"]["properties"]
                    .as_object_mut()
                    .expect("edit tool schema properties")
                    .retain(|name, _| name != "format" && !name.contains("verify"));
            }
        }
        def
    }
}

fn s_bool(desc: impl Into<String>) -> Value {
    json!({ "type": "boolean", "description": desc.into() })
}

fn s_enum(vals: &[&str], desc: impl Into<String>) -> Value {
    json!({ "type": "string", "enum": vals, "description": desc.into() })
}

fn s_int(min: usize, max: Option<usize>, desc: impl Into<String>) -> Value {
    let mut obj = Map::new();
    obj.insert("type".to_string(), json!("integer"));
    obj.insert("minimum".to_string(), json!(min));
    if let Some(m) = max {
        obj.insert("maximum".to_string(), json!(m));
    }
    obj.insert("description".to_string(), json!(desc.into()));
    Value::Object(obj)
}

fn s_str_array(min: Option<usize>, max: usize, desc: impl Into<String>) -> Value {
    let mut obj = Map::new();
    obj.insert("type".to_string(), json!("array"));
    if let Some(m) = min {
        obj.insert("minItems".to_string(), json!(m));
    }
    obj.insert("maxItems".to_string(), json!(max));
    obj.insert("items".to_string(), json!({ "type": "string" }));
    obj.insert("description".to_string(), json!(desc.into()));
    Value::Object(obj)
}

async fn dispatch_tool(
    name: &'static str,
    args: Value,
    cwd: PathBuf,
    cfg: ToolRuntimeConfig,
    ctx: DispatchContext,
) -> ToolOutput {
    match name {
        "batch_search" => {
            run_batch_search_with_cancel(args, &cwd, cfg, ctx.analyzer, ctx.call.cancel).await
        }
        "verify_delta" => {
            if !ctx.call.mcp_response && args.get("_recording_scope") == Some(&Value::Bool(true)) {
                let root = agyrs_core::paths::canonicalize_best_effort(&cwd);
                return ToolOutput::ok(agyrs_edits::resolve_session_id(&root, None));
            }
            crate::verify_delta::run(args, &cwd, ctx.call.session_id.as_deref()).await
        }
        "trace" => {
            crate::trace::run_trace_tool(
                args,
                &cwd,
                cfg,
                ctx.analyzer,
                ctx.call.cancel,
                &ctx.call.client_workspace_roots,
            )
            .await
        }
        "inspect" => {
            crate::inspect::run_inspect_tool(
                args,
                &cwd,
                cfg,
                ctx.analyzer,
                ctx.call.cancel,
                &ctx.call.client_workspace_roots,
            )
            .await
        }
        "code_actions" => {
            crate::code_actions::run_code_actions_tool(
                args,
                &cwd,
                cfg,
                ctx.analyzer,
                ctx.edits,
                ctx.call,
            )
            .await
        }
        "apply_edits" => {
            let out = ctx
                .edits
                .apply(args.clone(), &cwd, cfg, ctx.analyzer, ctx.call)
                .await;
            crate::lsp_rename::notify_lsp_after_apply(&cwd, &args, &out).await;
            out
        }
        "rename_symbol" => {
            crate::lsp_rename::run_rename_symbol_tool(
                args,
                &cwd,
                cfg,
                ctx.analyzer,
                ctx.edits,
                ctx.call,
                false,
            )
            .await
        }
        "changes" => {
            crate::changes::run_changes(args, &cwd, cfg, ctx.call, ctx.include_verification).await
        }
        "checkpoint" => {
            let mut out = ctx.edits.checkpoint(args, &cwd, cfg, ctx.call).await;
            crate::lsp_rename::notify_lsp_after_checkpoint(&mut out).await;
            out
        }
        "read_slices" => {
            crate::hooks::read_slices(
                args,
                &cwd,
                cfg,
                ctx.call.session_id.as_deref(),
                ctx.call.read_soft_bytes,
            )
            .await
        }
        "quick_outline" => {
            run_quick_outline_with_budget(args, &cwd, cfg, ctx.call.mcp_response).await
        }
        "analyze" => match args.get("action").and_then(Value::as_str) {
            Some("diagnostics") => {
                crate::lsp_tools::run_diagnostics_tool_with_roots(
                    args,
                    &cwd,
                    cfg,
                    ctx.analyzer,
                    ctx.call.cancel,
                    &ctx.call.client_workspace_roots,
                )
                .await
            }
            Some("semantic_refs") => {
                crate::lsp_tools::run_semantic_refs_tool_with_roots(
                    args,
                    &cwd,
                    cfg,
                    ctx.analyzer,
                    ctx.call.cancel,
                    &ctx.call.client_workspace_roots,
                )
                .await
            }
            _ => run_analyze(args, &cwd, cfg, ctx.analyzer).await,
        },
        "diagnostics" => {
            crate::lsp_tools::run_diagnostics_tool_with_roots(
                args,
                &cwd,
                cfg,
                ctx.analyzer,
                ctx.call.cancel,
                &ctx.call.client_workspace_roots,
            )
            .await
        }
        "semantic_refs" => {
            crate::lsp_tools::run_semantic_refs_tool_with_roots(
                args,
                &cwd,
                cfg,
                ctx.analyzer,
                ctx.call.cancel,
                &ctx.call.client_workspace_roots,
            )
            .await
        }
        "lsp_status" => {
            crate::lsp_tools::run_lsp_status_tool_with_roots(
                args,
                &cwd,
                &ctx.call.client_workspace_roots,
            )
            .await
        }
        "diff_impact" => run_diff_impact(args, &cwd, cfg, ctx.analyzer).await,
        "dep_graph" => run_dep_graph(args, &cwd, cfg, ctx.analyzer).await,
        "affected_tests" => run_affected_tests_json(args, &cwd, cfg, ctx.analyzer).await,
        "symbol_refs" => run_symbol_refs(args, &cwd, cfg, ctx.analyzer).await,
        "repo_map" => run_repo_map(args, &cwd, cfg, ctx.analyzer).await,
        "pack_context" => run_pack_context(args, &cwd, cfg, ctx.analyzer).await,
        other => ToolOutput::err(format!("Unknown tool: {other}")),
    }
}

pub const TOOL_SPECS: &[ToolSpec] = &[
    ToolSpec {
        name: "batch_search",
        cli_subcommand: "search",
        read_only: true,
        build_definition: build_batch_search_definition,
        extract_absolute_targets: |a| extract_abs_targets_for_tool("batch_search", a),
    },
    ToolSpec {
        name: "apply_edits",
        cli_subcommand: "apply",
        read_only: false,
        build_definition: build_apply_edits_definition,
        extract_absolute_targets: |a| extract_abs_targets_for_tool("apply_edits", a),
    },
    ToolSpec {
        name: "quick_outline",
        cli_subcommand: "outline",
        read_only: true,
        build_definition: build_quick_outline_definition,
        extract_absolute_targets: |a| extract_abs_targets_for_tool("quick_outline", a),
    },
    ToolSpec {
        name: "read_slices",
        cli_subcommand: "read",
        read_only: true,
        build_definition: build_read_slices_definition,
        extract_absolute_targets: |a| extract_abs_targets_for_tool("read_slices", a),
    },
    ToolSpec {
        name: "checkpoint",
        cli_subcommand: "checkpoint",
        read_only: false,
        build_definition: build_checkpoint_definition,
        extract_absolute_targets: |a| extract_abs_targets_for_tool("checkpoint", a),
    },
    ToolSpec {
        name: "analyze",
        cli_subcommand: "analyze",
        read_only: true,
        build_definition: build_analyze_definition,
        extract_absolute_targets: |a| extract_abs_targets_for_tool("analyze", a),
    },
    ToolSpec {
        name: "rename_symbol",
        cli_subcommand: "rename-symbol",
        read_only: false,
        build_definition: crate::lsp_rename::build_rename_symbol_definition,
        extract_absolute_targets: |a| extract_abs_targets_for_tool("rename_symbol", a),
    },
    ToolSpec {
        name: "inspect",
        cli_subcommand: "inspect",
        read_only: true,
        build_definition: crate::inspect::build_inspect_definition,
        extract_absolute_targets: |args| extract_abs_targets_for_tool("inspect", args),
    },
    ToolSpec {
        name: "code_actions",
        cli_subcommand: "code-actions",
        read_only: false,
        build_definition: crate::code_actions::build_code_actions_definition,
        extract_absolute_targets: |args| extract_abs_targets_for_tool("code_actions", args),
    },
    ToolSpec {
        name: "trace",
        cli_subcommand: "trace",
        read_only: true,
        build_definition: crate::trace::build_trace_definition,
        extract_absolute_targets: |args| extract_abs_targets_for_tool("trace", args),
    },
    ToolSpec {
        name: "verify_delta",
        cli_subcommand: "verify-delta",
        read_only: true,
        build_definition: crate::verify_delta::build_definition,
        extract_absolute_targets: |_| None,
    },
    ToolSpec {
        name: "changes",
        cli_subcommand: "changes",
        read_only: true,
        build_definition: crate::changes::build_definition,
        extract_absolute_targets: |_| None,
    },
];
pub const IPC_ONLY_CODE_TOOL_SPECS: &[IpcCodeToolSpec] = &[
    IpcCodeToolSpec {
        name: "diff_impact",
        cli_subcommand: "diff-impact",
        extract_absolute_targets: |a| extract_abs_targets_for_tool("diff_impact", a),
    },
    IpcCodeToolSpec {
        name: "dep_graph",
        cli_subcommand: "dep-graph",
        extract_absolute_targets: |a| extract_abs_targets_for_tool("dep_graph", a),
    },
    IpcCodeToolSpec {
        name: "affected_tests",
        cli_subcommand: "affected-tests",
        extract_absolute_targets: |a| extract_abs_targets_for_tool("affected_tests", a),
    },
    IpcCodeToolSpec {
        name: "symbol_refs",
        cli_subcommand: "refs",
        extract_absolute_targets: |a| extract_abs_targets_for_tool("symbol_refs", a),
    },
    IpcCodeToolSpec {
        name: "repo_map",
        cli_subcommand: "repo-map",
        extract_absolute_targets: |a| extract_abs_targets_for_tool("repo_map", a),
    },
    IpcCodeToolSpec {
        name: "pack_context",
        cli_subcommand: "pack",
        extract_absolute_targets: |a| extract_abs_targets_for_tool("pack_context", a),
    },
    IpcCodeToolSpec {
        name: "diagnostics",
        cli_subcommand: "diagnostics",
        extract_absolute_targets: |a| extract_abs_targets_for_tool("diagnostics", a),
    },
    IpcCodeToolSpec {
        name: "semantic_refs",
        cli_subcommand: "semantic-refs",
        extract_absolute_targets: |a| extract_abs_targets_for_tool("semantic_refs", a),
    },
    IpcCodeToolSpec {
        name: "lsp_status",
        cli_subcommand: "lsp",
        extract_absolute_targets: |a| extract_abs_targets_for_tool("lsp_status", a),
    },
];

fn build_checkpoint_definition(inline_max_bytes: usize) -> Value {
    json!({
        "name": "checkpoint",
        "title": "Edit checkpoint",
        "description": format!("Mark, inspect, or undo edits in this resident session since a checkpoint ({inline_max_bytes}B max)."),
        "annotations": tool_annotations(false),
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root for the checkpointed edits."),
                "action": s_enum(&["mark", "list", "diff", "rollback"], "Checkpoint operation."),
                "label": s_str("Label name for mark."),
                "target": s_str("Transaction ID, label, or 'last' for diff or rollback."),
                "paths": s_str_array(Some(1), 500, "Optional paths to scope diff or rollback."),
                "dry_run": s_bool("Preview rollback without modifying files."),
                "plan_rev": s_str("Require the rollback plan_rev from dry_run."),
                "force": s_bool("Overwrite manual edits during rollback."),
                "session_id": s_str("Optional checkpoint session scope ID.")
            }
        }
    })
}

pub static ANALYZE_ACTIONS: std::sync::LazyLock<Vec<&str>> = std::sync::LazyLock::new(|| {
    [
        agyrs_analyze::STATIC_ANALYZE_ACTIONS,
        &["diagnostics", "semantic_refs"],
    ]
    .concat()
});

fn build_analyze_definition(inline_max_bytes: usize) -> Value {
    let mut props = Map::new();
    for (k, v) in [
        (
            "action",
            s_enum(&ANALYZE_ACTIONS, "Analysis action to run."),
        ),
        ("cwd", s_str("Repository root.")),
        (
            "query",
            s_str("Task keywords. Omit query and symbol for module map."),
        ),
        ("since_rev", s_str("Previous task_context view_rev.")),
        (
            "paths",
            s_str_array(None, 200, "Target file or directory paths."),
        ),
        (
            "path",
            s_str("Target file. Diagnostics default to Git dirty files."),
        ),
        ("line", s_int(1, None, "1-based line (semantic_refs).")),
        (
            "character",
            s_int(0, None, "0-based UTF-16 column (semantic_refs)."),
        ),
        (
            "include_declaration",
            s_bool("Include declaration (semantic_refs)."),
        ),
        (
            "severity",
            s_enum(
                &["error", "warning", "info", "hint"],
                "Min severity (diagnostics).",
            ),
        ),
        ("base", s_str("Git ref or range.")),
        ("staged", s_bool("Inspect staged changes.")),
        ("with_callers", s_bool("Include callers (diff_impact).")),
        ("with_tests", s_bool("Suggest tests (diff_impact).")),
        (
            "max_callers_per_symbol",
            s_int(
                MIN_CALLERS_PER_SYMBOL,
                Some(MAX_CALLERS_PER_SYMBOL),
                "Max callers per symbol.",
            ),
        ),
        (
            "direction",
            s_enum(&["both", "deps", "rdeps"], "Graph direction (dep_graph)."),
        ),
        (
            "depth",
            s_int(
                MIN_DEP_GRAPH_DEPTH,
                Some(MAX_DEP_GRAPH_DEPTH),
                "Hop depth (dep_graph).",
            ),
        ),
        ("detect_cycles", s_bool("Detect cycles (dep_graph).")),
        (
            "include_external",
            s_bool("Include external imports (dep_graph)."),
        ),
        ("exclude_tests", s_bool("Skip test files.")),
        (
            "symbol",
            s_str("Target (task_context impact, symbol_refs, semantic_refs)."),
        ),
        (
            "def_file",
            s_str("Defining file (task_context/symbol_refs)."),
        ),
        ("include_imports", s_bool("Include imports (symbol_refs).")),
        (
            "max_results",
            s_int(
                MIN_REFS_RESULTS,
                Some(MAX_REFS_RESULTS),
                "Max results (symbol_refs/diagnostics/semantic_refs).",
            ),
        ),
        ("focus", s_str_array(None, 200, "Focus seeds (repo_map).")),
        ("diff", s_bool("Seed from git diff.")),
        (
            "mode",
            s_enum(&["auto", "signatures", "names"], "Map style (repo_map)."),
        ),
        (
            "max_files",
            s_int(
                MIN_REPO_MAP_FILES.min(MIN_PACK_FILES),
                Some(MAX_REPO_MAP_FILES.max(MAX_PACK_FILES)),
                "Max files (repo_map/pack_context).",
            ),
        ),
        ("exported_only", s_bool("Exported symbols only (repo_map).")),
        (
            "include",
            s_str_array(None, 200, "Include globs (pack_context)."),
        ),
        (
            "exclude",
            s_str_array(None, 200, "Exclude globs (pack_context)."),
        ),
        (
            "from_deps",
            s_int(
                MIN_DEP_GRAPH_DEPTH,
                Some(MAX_DEP_GRAPH_DEPTH),
                "Dep hops (pack_context).",
            ),
        ),
        ("include_rdeps", s_bool("Include rdeps (pack_context).")),
        (
            "compress",
            s_enum(&["none", "deps", "skeleton"], "Compression (pack_context)."),
        ),
        (
            "line_numbers",
            s_bool("Prefix line numbers (pack_context)."),
        ),
        (
            "max_chars",
            s_int(
                crate::lsp_tools::MIN_LSP_CHARS.min(inline_max_bytes),
                Some(inline_max_bytes),
                "Output char budget.",
            ),
        ),
    ] {
        props.insert(k.to_string(), v);
    }
    json!({
        "name": "analyze",
        "title": "Analyze repository",
        "description": format!("Start with task_context: module map, query for code/rules/tests or symbol for pre-edit impact. Actions: {} ({inline_max_bytes}B max).", ANALYZE_ACTIONS.join(", ")),
        "annotations": tool_annotations(true),
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "additionalProperties": false,
            "properties": Value::Object(props)
        }
    })
}

fn build_read_slices_definition(inline_max_bytes: usize) -> Value {
    let slice_props = json!({
        "path": {"type": "string"},
        "expected_rev": s_str("Require rev."),
        "since_rev": s_str("Path-only diff."),
        "start_char": {"type":"integer","minimum":0},
        "start_line": {"type": "integer", "minimum": 1},
        "end_line": {"type": "integer", "minimum": 1},
        "line": {"type": "integer", "minimum": 1},
        "radius": {"type": "integer", "minimum": 0, "maximum": MAX_SLICE_RADIUS, "default": 8},
        "symbol": s_str("Name, Parent::member or Parent.member."),
        "symbols": s_str_array(Some(1), 30, "Same file."),
        "kind": {"type":"string"},
        "context_lines": {"type": "integer", "minimum": 0, "maximum": MAX_SLICE_CONTEXT_LINES}
    });
    json!({
        "name": "read_slices",
        "title": "Read file slices",
        "description": format!("Lines or symbols + rev; replay cursor.arguments ({inline_max_bytes}B)."),
        "annotations": tool_annotations(true),
        "inputSchema": {
            "type": "object", "required": ["slices"], "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root."),
                "encoding": s_str("auto, utf-8, utf-16le/be, gb18030, gbk."),
                "session_id": s_str("History scope."),
                "since_rev": s_str("One file; resident function diff."),
                "dedup": s_bool("Skip unchanged ranges already read in session."),
                "max_chars": s_int(agyrs_core::limits::MIN_SLICE_MAX_CHARS.min(inline_max_bytes), Some(inline_max_bytes), "Char budget."),
                "skeleton_fallback": s_bool("Summarize oversized symbols."),
                "slices": {
                    "type": "array", "minItems": 1, "maxItems": 30,
                    "items": {
                        "type": "object", "required": ["path"], "additionalProperties": false,
                        "properties": slice_props
                    }
                }
            }
        }
    })
}

pub fn build_batch_search_definition(inline_max_bytes: usize) -> Value {
    let (min_max_chars, default_search_max_chars) =
        compute_default_max_chars(inline_max_bytes, DEFAULT_SEARCH_MIN_MAX_CHARS);
    let query_props = json!({
        "type": s_enum(&["text", "regex", "glob", "git", "fuzzy", "symbol", "ast"], "fuzzy: paths; symbol: name, path and doc terms."),
        "language": s_str("Required for ast ($X): rs/js/ts/tsx/py."),
        "pattern": s_str("Pattern, terms, or read-only git args."),
        "path": s_str("File or directory."),
        "glob": s_str("Glob; !dir/ excludes."),
        "kind": s_enum(&["file", "directory", "all"], "Glob; default file."),
        "max_depth": s_int(MIN_MAX_DEPTH, Some(MAX_MAX_DEPTH), "Directory depth."),
        "multiline": s_bool("Multiline regex."),
        "output_mode": s_enum(&["content", "files_with_matches", "count", "summary"], "Default content."),
        "file_type": s_str("Language or extension."),
        "sort_by": s_enum(&["path", "mtime"], "Default path."),
        "case_sensitive": s_bool("Text/regex true; glob false."),
        "context_lines": s_int(0, None, format!("Context lines (default 0, max {MAX_CONTEXT_LINES}).")),
        "max_results": s_int(MIN_MAX_RESULTS, Some(MAX_MAX_RESULTS), "Per query; default 40."),
        "max_line_chars": s_int(MIN_MAX_LINE_CHARS, Some(MAX_MAX_LINE_CHARS), "Default 240."),
        "include_ignored": s_bool("Include gitignored and hidden files."),
        "with_stats": s_bool("Include line/size stats for glob."),
        "encoding": s_str("Decoder: auto, utf-8, utf-16le, utf-16be, gb18030, or gbk."),
        "word_boundary": s_bool("Match whole ASCII identifier words."),
        "enclosing": s_bool("Annotate enclosing AST symbol."),
        "definition_body": s_bool("Include definitions + rev if they fit; else use read_slices."),
        "exclude_tests": s_bool("Skip conventional test files."),
        "enclosing_role": s_enum(&["all", "def", "ref"], "AST role."),
        "exclude_comments": s_bool("Skip matches in comments."),
        "exclude_strings": s_bool("Skip matches in string literals.")
    });
    json!({
        "name": "batch_search",
        "title": "Batch search",
        "description": format!(
            "Run 1-20 parallel searches. Use queries[].output_mode and max_depth for wide scans; defaults max_results={DEFAULT_MAX_RESULTS}, max_chars={default_search_max_chars}/{inline_max_bytes}B."
        ),
        "annotations": tool_annotations(true),
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root."),
                "result_offset": s_int(1, Some(MAX_MAX_RESULTS-1), "Cursor offset."),
                "expected_rev": s_str("Search cursor revision."),
                "queries": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_QUERIES_PER_CALL,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": query_props,
                        "required": ["type", "pattern"]
                    }
                },
                "max_chars": s_int(min_max_chars, Some(inline_max_bytes), format!("Output char budget (default {default_search_max_chars})."))
            },
            "required": ["queries"]
        }
    })
}

pub fn build_apply_edits_definition(inline_max_bytes: usize) -> Value {
    let max_verify_chars_upper = compute_max_verify_chars_upper(inline_max_bytes);
    let min_verify_chars = MIN_VERIFY_MAX_CHARS.min(max_verify_chars_upper);
    let default_verify_chars = DEFAULT_VERIFY_MAX_CHARS.min(max_verify_chars_upper);
    let hunk_with_desc = json!({
        "target": s_str("Literal or regex in original."),
        "symbol": s_str("Symbol scope (e.g. Type::method)."),
        "end_target": s_str("Inclusive whole-line end anchor."),
        "replacement": s_str("Replacement text."),
        "insert": s_enum(&["before", "after"], "Insert whole lines at target."),
        "start_line": s_int(1, None, "First line (1-based)."),
        "end_line": s_int(1, None, "Last line (inclusive)."),
        "replace_all": s_bool("Replace all matches in range."),
        "ignore_indentation": s_bool("Ignore indentation and re-indent."),
        "regex": s_bool("Use regex target ($1/\\1 refs)."),
        "regex_flags": s_str("Regex flags (e.g. i, m, s).")
    });
    let mut edit_item_props = hunk_with_desc
        .as_object()
        .cloned()
        .expect("hunk properties object");
    let mut compact_hunk_props = edit_item_props.clone();
    for val in compact_hunk_props.values_mut() {
        if let Some(obj) = val.as_object_mut() {
            obj.remove("description");
        }
    }
    edit_item_props.insert("path".to_string(), s_str("Relative or absolute file path."));
    edit_item_props.insert(
        "hunks".to_string(),
        json!({
            "type": "array",
            "description": "Hunks against original content.",
            "items": {
                "type": "object",
                "additionalProperties": false,
                "properties": Value::Object(compact_hunk_props),
                "required": ["target", "replacement"]
            }
        }),
    );
    edit_item_props.insert(
        "create".to_string(),
        s_str("Create file with this content."),
    );
    edit_item_props.insert(
        "overwrite".to_string(),
        s_bool("Allow create to overwrite."),
    );
    edit_item_props.insert("expected_rev".into(), s_str("12-hex rev for CAS check."));
    edit_item_props.insert(
        "ast".into(),
        json!({
            "type":"object", "additionalProperties":false,
            "description":"All AST hits; requires expected_rev. Preview first.",
            "properties":{
                "language":{"type":"string"},
                "pattern":{"type":"string"},
                "replacement":{"type":"string"}
            },
            "required":["language","pattern","replacement"]
        }),
    );
    edit_item_props.insert(
        "patch".into(),
        s_str("Single-file diff; prefer count-free @@ or @@ <anchor> headers."),
    );
    edit_item_props.insert("delete".to_string(), s_bool("Delete file at path."));
    edit_item_props.insert("rename_to".to_string(), s_str("Rename/move destination."));
    edit_item_props.insert(
        "replace_symbol".to_string(),
        s_str("Replace named AST symbol."),
    );
    edit_item_props.insert(
        "insert_symbol".to_string(),
        s_str("Insert before/after named AST symbol."),
    );
    edit_item_props.insert("delete_symbol".into(), s_str("Delete named AST symbol."));
    json!({
        "name": "apply_edits",
        "title": "Apply atomic edits",
        "description": format!(
            "Atomic CAS: mix disjoint hunks[] and symbol edits on one snapshot, or use patch. end_target=whole-line range, insert=before|after (whole-line). Optional verify ({DEFAULT_VERIFY_TIMEOUT_MS}ms/{default_verify_chars}c); {inline_max_bytes}B max."
        ),
        "annotations": tool_annotations_with_open_world(false, true),
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root (writes outside cwd rejected)."),
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_EDITS_PER_CALL,
                    "description": format!("1-{MAX_EDITS_PER_CALL} file operations."),
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": Value::Object(edit_item_props),
                        "required": ["path"]
                    }
                },
                "dry_run": s_bool("Preview edits without writing."),
                "best_effort": s_bool("Commit valid files despite failures."),
                "show_diff": s_bool("Include unified diff."),
                "format": s_bool("Format planned writes before commit."),
                "syntax_check": s_enum(&["off", "warn", "strict"], "Tree-sitter syntax gate (default warn)."),
                "rollback_on_verify_fail": s_bool("Restore edits if verify fails."),
                "strict_rev": s_bool("Reject stale revs and range shifts."),
                "verify": s_str("Post-commit command."),
                "verify_record": s_bool("Record sync verify fingerprints."),
                "verify_cwd": s_str("Working dir for verify."),
                "verify_shell": s_enum(&["bash", "pwsh", "python"], "Verify shell."),
                "verify_foreground_wait_ms": s_int(1, Some(MAX_VERIFY_TIMEOUT_MS as usize), "Wait ms before job_wait handoff."),
                "verify_timeout_ms": s_int(MIN_VERIFY_TIMEOUT_MS as usize, Some(MAX_VERIFY_TIMEOUT_MS as usize), format!("Verify timeout ms (default {DEFAULT_VERIFY_TIMEOUT_MS}).")),
                "max_verify_chars": s_int(min_verify_chars, Some(max_verify_chars_upper), format!("Max verify chars (default {default_verify_chars}).")),
                "session_id": s_str("Checkpoint session scope ID.")
            },
            "required": ["edits"]
        }
    })
}

pub fn build_quick_outline_definition(inline_max_bytes: usize) -> Value {
    let (min_max_chars, default_outline_max_chars) =
        compute_default_max_chars(inline_max_bytes, DEFAULT_OUTLINE_MIN_MAX_CHARS);
    json!({
        "name": "quick_outline",
        "title": "Quick AST outline",
        "description": format!(
            "Extract AST outlines for files (>800L; max {MAX_OUTLINES}) and dirs (max {MAX_DIR_OUTLINE_FILES} files). Set view, kinds, filter or symbols[] (Parent.member/Parent::member), exported_only, and signatures (compact type fields); max_chars={default_outline_max_chars}/{inline_max_bytes}B."
        ),
        "annotations": tool_annotations(true),
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root (optional for abs paths)."),
                "paths": s_str_array(Some(1), MAX_OUTLINES, format!("1-{MAX_OUTLINES} file or dir paths.")),
                "view": s_enum(&["auto", "names", "standard"], "Layout: auto, names, or standard."),
                "kinds": s_str("Comma-separated kinds (e.g. struct,fn,method)."),
                "filter": s_str("Name, /regex/, or Parent::member filter."),
                "symbols": s_str_array(Some(1), MAX_SYMBOLS_FILTER, format!("Up to {MAX_SYMBOLS_FILTER} exact symbol selectors.")),
                "exported_only": s_bool("Include only exported symbols."),
                "signatures": s_bool("Include docs, signatures, and type fields."),
                "encoding": s_str("Decoder: auto, utf-8, utf-16le, utf-16be, gb18030, or gbk."),
                "max_chars": s_int(min_max_chars, Some(inline_max_bytes), format!("Output char budget (default {default_outline_max_chars})."))
            },
            "required": ["paths"]
        }
    })
}

#[derive(Clone)]
struct ToolRegisterEnv {
    inline_max_bytes: usize,
    include_verification: bool,
    analyzer: Arc<dyn AstAnalyzer>,
    workspace_engine: &'static agyrs_core::workspace::WorkspaceEngine,
    plugin_root: Arc<Option<PathBuf>>,
    edits: EditServices,
}

impl ToolRegisterEnv {
    fn new(plugin_root: Option<PathBuf>, edits: EditServices) -> Self {
        Self {
            inline_max_bytes: resolve_inline_max_bytes(None),
            include_verification: false,
            analyzer: Arc::new(TreeSitterAstAnalyzer),
            workspace_engine: agyrs_core::workspace::WorkspaceEngine::global(),
            plugin_root: Arc::new(plugin_root),
            edits,
        }
    }
}

pub fn rejected_before_dispatch(
    name: &str,
    args: &Map<String, Value>,
    message: String,
) -> ToolOutput {
    let output = ToolOutput::err(message);
    if crate::protocol::is_file_write_tool(name) {
        let verify = ["verify", "verify_cwd"]
            .iter()
            .any(|key| args.get(*key).is_some_and(|value| !value.is_null()));
        agyrs_edits::without_edits(output, verify)
    } else {
        output
    }
}

fn build_registered_tool(
    name: &'static str,
    definition: Value,
    extract_absolute_targets: fn(&Map<String, Value>) -> Option<Vec<PathBuf>>,
    env: &ToolRegisterEnv,
) -> RegisteredTool {
    let config = ToolRuntimeConfig {
        inline_max_bytes: env.inline_max_bytes,
        call_timeout_secs: MCP_CALL_BUDGET_SEC,
        workspace_engine: Some(env.workspace_engine),
        spill_enabled: true,
        spill_max_chars: agyrs_core::spill::DEFAULT_SPILL_MAX_CHARS,
    };
    let analyzer = Arc::clone(&env.analyzer);
    let plugin_root = Arc::clone(&env.plugin_root);
    let edits = env.edits.clone();
    let include_verification = env.include_verification;
    RegisteredTool {
        name: name.to_string(),
        definition,
        handler: Arc::new(
            move |args: Map<String, Value>, default_root, overrides: ToolCallOverrides| {
                let analyzer = Arc::clone(&analyzer);
                let edits = edits.clone();
                let pr = Arc::clone(&plugin_root);
                let effective_config = ToolRuntimeConfig {
                    inline_max_bytes: overrides
                        .inline_max_bytes
                        .unwrap_or(config.inline_max_bytes),
                    call_timeout_secs: overrides
                        .call_timeout_secs
                        .unwrap_or(config.call_timeout_secs),
                    spill_enabled: overrides.mcp_response && config.spill_enabled,
                    ..config
                };
                Box::pin(async move {
                    let proc_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                    let resolved = match resolve_tool_cwd(
                        &args,
                        default_root.as_deref(),
                        &proc_cwd,
                        pr.as_deref(),
                        extract_absolute_targets,
                    ) {
                        Ok(p) => p,
                        Err(message) => return rejected_before_dispatch(name, &args, message),
                    };
                    let context = DispatchContext {
                        analyzer,
                        edits,
                        include_verification,
                        call: overrides,
                    };
                    dispatch_tool(
                        name,
                        Value::Object(args),
                        resolved,
                        effective_config,
                        context,
                    )
                    .await
                })
            },
        ),
    }
}

/// Registers CLI-only read-only code analysis tools for warm IPC dispatch without exposing them in MCP `tools/list`.
pub fn register_ipc_only_tools(plugin_root: Option<PathBuf>) -> Vec<RegisteredTool> {
    let env = ToolRegisterEnv::new(plugin_root, EditServices::default());
    IPC_ONLY_CODE_TOOL_SPECS
        .iter()
        .map(|spec| {
            build_registered_tool(spec.name, Value::Null, spec.extract_absolute_targets, &env)
        })
        .collect()
}

#[cfg(test)]
pub fn register_default_tools(
    filter: Option<&HashSet<String>>,
    plugin_root: Option<PathBuf>,
) -> Vec<RegisteredTool> {
    register_tools_with_mode(filter, false, plugin_root)
}

pub fn register_tools_with_mode(
    filter: Option<&HashSet<String>>,
    read_only: bool,
    plugin_root: Option<PathBuf>,
) -> Vec<RegisteredTool> {
    register_tools_with_services(filter, read_only, plugin_root, EditServices::default())
}

pub fn register_tools_with_services(
    filter: Option<&HashSet<String>>,
    read_only: bool,
    plugin_root: Option<PathBuf>,
    edits: EditServices,
) -> Vec<RegisteredTool> {
    let mut env = ToolRegisterEnv::new(plugin_root, edits);
    env.include_verification = filter.is_none_or(|names| names.contains("verify_delta"));
    let command_execution_allowed = env.edits.command_execution_allowed();
    let host = agyrs_core::limits::HostProfile::resolve("");

    TOOL_SPECS
        .iter()
        .filter(|spec| {
            (!read_only || spec.read_only) && filter.is_none_or(|set| set.contains(spec.name))
        })
        .map(|spec| {
            build_registered_tool(
                spec.name,
                spec.build_definition_for(
                    host.for_tool(spec.name).inline_max_bytes,
                    command_execution_allowed,
                ),
                spec.extract_absolute_targets,
                &env,
            )
        })
        .collect()
}

#[cfg(test)]
mod api_impact_tests {
    use super::*;
    use agyrs_core::ToolRuntimeConfig;
    use agyrs_edits::run_apply_edits_with_provider;

    #[tokio::test]
    async fn apply_edits_reports_exported_signature_changes_without_false_positives_on_body_edits()
    {
        let dir = std::env::temp_dir().join(format!(
            "agyrs-api-impact-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("lib.rs");
        std::fs::write(
            &file,
            "pub fn calc(a: i32) -> i32 {\n    a + 1\n}\npub fn legacy() -> i32 { 0 }\n",
        )
        .unwrap();

        let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
        std::fs::write(dir.join("usage.rs"), "fn usage() { calc(1); }").unwrap();
        let engine = agyrs_core::workspace::WorkspaceEngine::global();
        let repo = engine.get_or_create_repo(&dir);
        repo.sync_if_needed(true);
        let cfg = ToolRuntimeConfig {
            workspace_engine: Some(engine),
            ..Default::default()
        };

        // 1. Body-only edit via flat single-hunk shorthand must NOT emit [api-impact: ...].
        let body_out = run_apply_edits_with_provider(
            json!({
                "edits": [{
                    "path": "lib.rs",
                    "target": "a + 1",
                    "replacement": "a + 2"
                }]
            }),
            &dir,
            cfg,
            Some(Arc::clone(&analyzer)),
        )
        .await;
        assert!(!body_out.is_error, "{}", body_out.text);
        assert!(
            !body_out.text.contains("[api-impact:"),
            "body-only edit should not emit api-impact hint: {}",
            body_out.text
        );

        // 2. Signature change + exported symbol removal must emit compact [api-impact: ...] hint.
        let sig_out = run_apply_edits_with_provider(
            json!({
                "edits": [{
                    "path": "lib.rs",
                    "target": "pub fn calc(a: i32) -> i32 {\n    a + 2\n}\npub fn legacy() -> i32 { 0 }",
                    "replacement": "pub fn calc(a: i32, b: i32) -> i32 {\n    a + b\n}"
                }]
            }),
            &dir,
            cfg,
            Some(Arc::clone(&analyzer)),
        )
        .await;
        assert!(!sig_out.is_error, "{}", sig_out.text);
        assert!(
            sig_out
                .text
                .contains("[api-impact: 2 exported symbol(s) changed/removed:")
                && sig_out.text.contains("lib.rs:calc [sig changed]")
                && sig_out
                    .text
                    .contains("calc [sig changed] (~1 external candidate files in index)")
                && sig_out
                    .text
                    .contains("legacy [removed] (~0 external candidate files in index)")
                && sig_out.text.contains("agyrs diff-impact"),
            "unexpected api-impact output: {}",
            sig_out.text
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_core::paths::normalize_lexical;

    #[test]
    fn apply_edits_abs_targets_allow_omitted_verify_cwd() {
        let base = normalize_lexical(
            &std::env::temp_dir().join(format!("agyrs-verify-cwd-infer-{}", std::process::id())),
        );
        let pkg_a = base.join("pkg-a");
        let pkg_b = base.join("pkg-b");
        let plugin_dir = base.join("plugin-install");
        std::fs::create_dir_all(&pkg_a).expect("mkdir pkg_a");
        std::fs::create_dir_all(&pkg_b).expect("mkdir pkg_b");
        std::fs::create_dir_all(&plugin_dir).expect("mkdir plugin_dir");
        let file_a = pkg_a.join("a.rs");
        std::fs::write(&file_a, "fn a() {}\n").expect("write a.rs");

        let extract_apply = |a: &Map<String, Value>| extract_abs_targets_for_tool("apply_edits", a);
        // 1. String `verify` without `verify_cwd` returns edit paths and infers workspace cwd.
        let omitted = json!({
            "edits": [{ "path": file_a, "target": "a", "replacement": "b" }],
            "verify": "cargo test"
        });
        let omitted_map = omitted.as_object().expect("obj");
        assert_eq!(extract_apply(omitted_map), Some(vec![file_a.clone()]));
        let inferred = resolve_tool_cwd(
            omitted_map,
            None,
            &plugin_dir,
            Some(&plugin_dir),
            extract_apply,
        )
        .expect("omitted verify_cwd must infer cwd from edits");
        assert_eq!(inferred, pkg_a);

        // 2. String `verify` with explicit `verify_cwd: null` also returns edit paths.
        let null_cwd = json!({
            "edits": [{ "path": file_a, "target": "a", "replacement": "b" }],
            "verify": "cargo test",
            "verify_cwd": null
        });
        assert_eq!(
            extract_apply(null_cwd.as_object().expect("obj")),
            Some(vec![file_a.clone()])
        );

        // 3. Object `verify: {"command": "..."}` omitting `cwd` (or `cwd: null`) returns edit paths.
        let obj_omitted = json!({
            "edits": [{ "path": file_a, "target": "a", "replacement": "b" }],
            "verify": { "command": "cargo test" }
        });
        assert_eq!(
            extract_apply(obj_omitted.as_object().expect("obj")),
            Some(vec![file_a.clone()])
        );
        let obj_null = json!({
            "edits": [{ "path": file_a, "target": "a", "replacement": "b" }],
            "verify": { "command": "cargo test", "cwd": null },
            "verify_cwd": null
        });
        assert_eq!(
            extract_apply(obj_null.as_object().expect("obj")),
            Some(vec![file_a.clone()])
        );

        // 4. Relative `verify_cwd` (string or object `verify.cwd`) still returns `None`.
        let rel_top = json!({
            "edits": [{ "path": file_a, "target": "a", "replacement": "b" }],
            "verify": "cargo test",
            "verify_cwd": "sub"
        });
        assert_eq!(extract_apply(rel_top.as_object().expect("obj")), None);
        let rel_obj = json!({
            "edits": [{ "path": file_a, "target": "a", "replacement": "b" }],
            "verify": { "command": "cargo test", "cwd": "sub" }
        });
        assert_eq!(extract_apply(rel_obj.as_object().expect("obj")), None);

        // 5. Explicit absolute `verify_cwd` (and object `verify.cwd`) is included in targets.
        let abs_top = json!({
            "edits": [{ "path": file_a, "target": "a", "replacement": "b" }],
            "verify": "cargo test",
            "verify_cwd": pkg_b
        });
        let abs_top_map = abs_top.as_object().expect("obj");
        assert_eq!(
            extract_apply(abs_top_map),
            Some(vec![file_a.clone(), pkg_b.clone()])
        );
        let inferred_both = resolve_tool_cwd(
            abs_top_map,
            None,
            &plugin_dir,
            Some(&plugin_dir),
            extract_apply,
        )
        .expect("absolute verify_cwd should infer common ancestor");
        assert_eq!(inferred_both, base);

        let abs_obj = json!({
            "edits": [{ "path": file_a, "target": "a", "replacement": "b" }],
            "verify": { "command": "cargo test", "cwd": pkg_b }
        });
        assert_eq!(
            extract_apply(abs_obj.as_object().expect("obj")),
            Some(vec![file_a, pkg_b])
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn checkpoint_infers_cwd_from_abs_paths_and_sibling_roots_preserve_sub_cwd_confinement() {
        use crate::protocol::sibling_workspace_roots;

        let base = normalize_lexical(
            &std::env::temp_dir().join(format!("agyrs-sibling-roots-{}", std::process::id())),
        );
        let root_a = base.join("repo-a");
        let sub_a = root_a.join("crates").join("sub");
        let root_b = base.join("repo-b");
        let unrelated = base.join("unrelated");
        let plugin_dir = base.join("plugin");
        for d in [&sub_a, &root_b, &unrelated, &plugin_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let file_a = root_a.join("a.rs");
        std::fs::write(&file_a, "fn a() {}\n").expect("write a.rs");

        // 1. checkpoint infers cwd from absolute paths when cwd is omitted.
        let extract_cp = |a: &Map<String, Value>| extract_abs_targets_for_tool("checkpoint", a);
        let cp_args = json!({ "action": "diff", "target": "t001", "paths": [file_a] });
        let inferred = resolve_tool_cwd(
            cp_args.as_object().expect("obj"),
            None,
            &plugin_dir,
            Some(&plugin_dir),
            extract_cp,
        )
        .expect("checkpoint should infer cwd from absolute paths");
        assert_eq!(inferred, root_a);

        // 2. Single-root workspace grants nothing extra.
        assert!(sibling_workspace_roots(&root_a, std::slice::from_ref(&root_a)).is_empty());

        // 3. Multi-root with cwd inside root_a/crates/sub grants disjoint root_b, NEVER ancestor root_a.
        let roots = vec![root_a.clone(), root_b.clone()];
        assert_eq!(
            sibling_workspace_roots(&sub_a, &roots),
            vec![root_b.clone()]
        );
        assert_eq!(sibling_workspace_roots(&root_a, &roots), vec![root_b]);

        // 4. Unrelated explicit cwd outside all client roots gets nothing extra.
        assert!(sibling_workspace_roots(&unrelated, &roots).is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn analyze_tool_executes_and_edit_services_gate_format_without_command_exec() {
        let dir = normalize_lexical(
            &std::env::temp_dir().join(format!("agyrs-analyze-format-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("mkdir src");
        let file = dir.join("src/lib.rs");
        std::fs::write(&file, "pub fn demo() -> i32 { 1 }\n").expect("write lib.rs");

        let tools = register_tools_with_services(
            None,
            false,
            None,
            EditServices::default().with_command_execution(false),
        );
        let analyze_tool = tools
            .iter()
            .find(|t| t.name == "analyze")
            .expect("analyze tool registered");
        let analyze_args = json!({ "action": "symbol_refs", "symbol": "demo" })
            .as_object()
            .expect("obj")
            .clone();
        let analyze_out = (analyze_tool.handler)(
            analyze_args,
            Some(dir.clone()),
            ToolCallOverrides::default(),
        )
        .await;
        assert!(!analyze_out.is_error, "{}", analyze_out.text);
        assert!(
            analyze_out.text.contains("src/lib.rs"),
            "{}",
            analyze_out.text
        );

        let apply_tool = tools
            .iter()
            .find(|t| t.name == "apply_edits")
            .expect("apply_edits tool registered");
        let format_args = json!({
            "edits": [{ "path": "src/lib.rs", "target": "1", "replacement": "2" }],
            "format": true,
            "session_id": "sess-fmt"
        })
        .as_object()
        .expect("obj")
        .clone();
        let denied =
            (apply_tool.handler)(format_args, Some(dir.clone()), ToolCallOverrides::default())
                .await;
        assert!(
            denied.is_error,
            "format:true must be rejected without command exec"
        );
        assert!(
            denied.text.contains("Command execution is disabled") && denied.text.contains("format"),
            "unexpected error: {}",
            denied.text
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("read unchanged"),
            "pub fn demo() -> i32 { 1 }\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_write_tool_and_ipc_forwardable_catalogs_stay_in_lockstep() {
        let mut expected_ipc: Vec<&str> = TOOL_SPECS
            .iter()
            .map(|spec| spec.name)
            .chain(IPC_ONLY_CODE_TOOL_SPECS.iter().map(|spec| spec.name))
            .collect();
        expected_ipc.sort_unstable();
        let mut actual_ipc: Vec<&str> = crate::ipc::IPC_FORWARDABLE_TOOLS.to_vec();
        actual_ipc.sort_unstable();
        assert_eq!(actual_ipc, expected_ipc);

        let mut expected_file_writes: Vec<&str> = TOOL_SPECS
            .iter()
            .filter(|spec| !spec.read_only && spec.name != "checkpoint")
            .map(|spec| spec.name)
            .collect();
        expected_file_writes.sort_unstable();
        let mut actual_file_writes: Vec<&str> = crate::protocol::FILE_WRITE_TOOLS.to_vec();
        actual_file_writes.sort_unstable();
        assert_eq!(actual_file_writes, expected_file_writes);

        for spec in TOOL_SPECS {
            let expected = !spec.read_only && spec.name != "checkpoint";
            assert_eq!(
                crate::protocol::is_file_write_tool(spec.name),
                expected,
                "tool={} read_only={}",
                spec.name,
                spec.read_only
            );
        }
        assert!(!crate::protocol::is_file_write_tool("checkpoint"));
        assert!(!crate::protocol::is_file_write_tool("batch_search"));
        assert!(!crate::protocol::is_file_write_tool("unknown_tool"));
    }
}
