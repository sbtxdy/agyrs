mod edit_schema;
pub use edit_schema::build_apply_edits_definition;

use crate::edit_services::EditServices;
use crate::protocol::{RegisteredTool, ToolCallOverrides};
use crate::roots::extract_abs_targets_for_tool;
use crate::schema::{s_bool, s_enum, s_int, s_str, s_str_array, tool_annotations};
use agyrs_analyze::{
    MAX_CALLERS_PER_SYMBOL, MAX_DEP_GRAPH_DEPTH, MAX_PACK_FILES, MAX_REFS_RESULTS,
    MAX_REPO_MAP_FILES, MIN_CALLERS_PER_SYMBOL, MIN_DEP_GRAPH_DEPTH, MIN_PACK_FILES,
    MIN_REFS_RESULTS, MIN_REPO_MAP_FILES, run_affected_tests_json, run_analyze, run_dep_graph,
    run_diff_impact, run_pack_context, run_repo_map, run_symbol_refs,
};
use agyrs_core::limits::{
    DEFAULT_OUTLINE_MIN_MAX_CHARS, DEFAULT_SEARCH_MIN_MAX_CHARS, HostKind, HostProfile,
    MCP_CALL_BUDGET_SEC, compute_default_max_chars, resolve_inline_max_bytes,
};
use agyrs_core::paths::resolve_tool_cwd;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_outline::{
    MAX_DIR_OUTLINE_FILES, MAX_OUTLINES, MAX_SLICE_CONTEXT_LINES, MAX_SLICE_RADIUS,
    MAX_SYMBOLS_FILTER, TreeSitterAstAnalyzer, run_quick_outline_with_budget,
};
use agyrs_search::{
    DEFAULT_FUZZY_MAX_RESULTS, DEFAULT_MAX_RESULTS, MAX_CONTEXT_LINES, MAX_MAX_DEPTH,
    MAX_MAX_LINE_CHARS, MAX_MAX_RESULTS, MAX_QUERIES_PER_CALL, MIN_MAX_DEPTH, MIN_MAX_LINE_CHARS,
    MIN_MAX_RESULTS, run_batch_search_with_cancel,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

/// Describe the parser actually linked into this binary, including feature unification.
pub fn tree_sitter_manifest() -> Value {
    let (available, omitted) = TreeSitterAstAnalyzer::grammar_names();
    json!({
        "profile": TreeSitterAstAnalyzer::GRAMMAR_PROFILE,
        "available": available,
        "omitted": omitted,
    })
}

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
        self.build_definition_with_capabilities(inline_max_bytes, command_execution_allowed, true)
    }

    pub fn build_definition_with_capabilities(
        &self,
        inline_max_bytes: usize,
        command_execution_allowed: bool,
        can_handoff: bool,
    ) -> Value {
        let mut def = (self.build_definition)(inline_max_bytes);
        if matches!(self.name, "apply_edits" | "rename_symbol") {
            def["annotations"]["openWorldHint"] = Value::Bool(command_execution_allowed);
            if !command_execution_allowed {
                def["inputSchema"]["properties"]
                    .as_object_mut()
                    .expect("edit tool schema properties")
                    .retain(|name, _| {
                        !matches!(name.as_str(), "format" | "preview_format")
                            && !name.contains("verify")
                    });
            } else if !can_handoff {
                def["inputSchema"]["properties"]
                    .as_object_mut()
                    .expect("edit tool schema properties")
                    .remove("verify_foreground_wait_ms");
            }
        }
        def
    }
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
                return ToolOutput::ok(agyrs_edits::resolve_session_id(
                    &root,
                    ctx.call.session_id.as_deref(),
                ));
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
            let session = ctx.call.coverage_session(&cwd, None);
            crate::inspect::run_inspect_tool_scoped(
                args,
                &cwd,
                cfg,
                ctx.analyzer,
                ctx.call.cancel,
                &ctx.call.client_workspace_roots,
                &session,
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
            // The resident cache fills in omitted edits before the write. Notify from that same request.
            let mut args = args;
            let cancel = ctx.call.cancel.clone();
            let notify_peer = ctx.call.notify_peer;
            let out = ctx
                .edits
                .apply(&mut args, &cwd, cfg, ctx.analyzer, ctx.call)
                .await;
            crate::lsp_rename::notify_after_apply(&cwd, &args, &out, notify_peer, cancel.as_ref())
                .await;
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
            let cancel = ctx.call.cancel.clone();
            let notify_peer = ctx.call.notify_peer;
            let mut out = ctx.edits.checkpoint(args, &cwd, cfg, ctx.call).await;
            crate::lsp_rename::notify_after_checkpoint(
                &mut out,
                &cwd,
                notify_peer,
                cancel.as_ref(),
            )
            .await;
            out
        }
        "read_slices" => crate::hooks::read_slices(args, &cwd, cfg, ctx.call).await,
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
            Some("lsp_status") => {
                crate::lsp_tools::run_analyze_lsp_status(
                    args,
                    &cwd,
                    cfg,
                    &ctx.call.client_workspace_roots,
                )
                .await
            }
            Some("pack_context") => {
                let session = ctx.call.coverage_session(&cwd, None);
                agyrs_analyze::with_pack_reads(
                    run_analyze(args, &cwd, cfg, ctx.analyzer),
                    move |path, source, end| {
                        agyrs_outline::coverage::record(
                            &session,
                            path,
                            source,
                            1,
                            end,
                            agyrs_outline::coverage::Origin::PackContext,
                        );
                    },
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
                cfg.inline_max_bytes,
                &ctx.call.client_workspace_roots,
                ctx.call.sessions.as_deref(),
            )
            .await
        }
        "diff_impact" => run_diff_impact(args, &cwd, cfg, ctx.analyzer).await,
        "dep_graph" => run_dep_graph(args, &cwd, cfg, ctx.analyzer).await,
        "affected_tests" => run_affected_tests_json(args, &cwd, cfg, ctx.analyzer).await,
        "symbol_refs" => run_symbol_refs(args, &cwd, cfg, ctx.analyzer).await,
        "repo_map" => run_repo_map(args, &cwd, cfg, ctx.analyzer).await,
        "pack_context" => {
            let session = ctx.call.coverage_session(&cwd, None);
            agyrs_analyze::with_pack_reads(
                run_pack_context(args, &cwd, cfg, ctx.analyzer),
                move |path, source, end| {
                    agyrs_outline::coverage::record(
                        &session,
                        path,
                        source,
                        1,
                        end,
                        agyrs_outline::coverage::Origin::PackContext,
                    );
                },
            )
            .await
        }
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

pub static ANALYZE_ACTIONS: std::sync::LazyLock<Vec<&str>> =
    std::sync::LazyLock::new(|| agyrs_analyze::arguments::action_names().collect());

fn build_analyze_definition(inline_max_bytes: usize) -> Value {
    let mut props = Map::new();
    for (k, v) in [
        (
            "action",
            s_enum(&ANALYZE_ACTIONS, "Analysis action to run."),
        ),
        ("cwd", s_str("Repository root.")),
        ("patch", s_str("Codex *** Begin Patch text (patch_impact).")),
        (
            "query",
            s_str("Task keywords. Omit query and symbol for module map."),
        ),
        ("since_rev", s_str("Previous task_context view_rev.")),
        (
            "history_impact",
            s_bool("Git co-change hints (affected_tests)."),
        ),
        (
            "paths",
            s_str_array(None, 200, "Target file or directory paths."),
        ),
        (
            "path",
            s_str("Target file or project (diagnostics, semantic_refs, lsp_status)."),
        ),
        (
            "language",
            s_str("LSP language for lsp_status project discovery."),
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
        ("with_callers", s_bool("Include callers (diff/patch).")),
        ("with_tests", s_bool("Suggest tests (diff/patch).")),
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
        "error_cursor": {"type":"string"},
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
                "dedup": s_bool("Skip unchanged ranges read this session."),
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
        "language": s_str(if TreeSitterAstAnalyzer::GRAMMAR_PROFILE == "full" {
            "ast ($X, $_, $$$ARGS): rs/js/ts/tsx/py/go/c/cpp/cs/ps1/java/bash."
        } else {
            "ast ($X, $_, $$$ARGS): rs/js/ts/tsx/py/go/c/cpp/ps1/java/bash."
        }),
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
        "max_results": s_int(MIN_MAX_RESULTS, Some(MAX_MAX_RESULTS), format!("Default {DEFAULT_MAX_RESULTS}, fuzzy {DEFAULT_FUZZY_MAX_RESULTS}.")),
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
            "Run 1-20 parallel searches. Use queries[].output_mode and max_depth for wide scans. Default max_chars={default_search_max_chars}/{inline_max_bytes}B."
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
                "kinds": s_str("Comma-separated kinds. callable includes fn and method."),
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
        let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
        let workspace_engine = agyrs_core::workspace::WorkspaceEngine::global();
        workspace_engine.register_snapshot_parser(Arc::clone(&analyzer));
        Self {
            inline_max_bytes: resolve_inline_max_bytes(None),
            include_verification: false,
            analyzer,
            workspace_engine,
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
                    let mut overrides = overrides;
                    if let Err(message) = overrides.bind_session(name, &args, &resolved) {
                        return rejected_before_dispatch(name, &args, message);
                    }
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

impl RegisteredTool {
    /// Rebuild only catalog definitions with their original execution and handoff capabilities.
    /// A caller may register its own definition under a built-in name.
    pub(crate) fn definition_for(&self, registered: HostProfile, host: HostProfile) -> Value {
        let before = registered.for_tool(&self.name).inline_max_bytes;
        let effective = host.for_tool(&self.name);
        let after = effective.inline_max_bytes;
        if let Some(spec) = TOOL_SPECS.iter().find(|spec| spec.name == self.name) {
            let properties = &self.definition["inputSchema"]["properties"];
            let build = |limit| {
                spec.build_definition_with_capabilities(
                    limit,
                    properties.get("verify").is_some(),
                    properties.get("verify_foreground_wait_ms").is_some(),
                )
            };
            if self.definition == build(before) {
                let mut definition = if before != after {
                    build(after)
                } else {
                    self.definition.clone()
                };
                if effective.kind != HostKind::Generic {
                    crate::schema::apply_tool_metadata(&mut definition, false, effective);
                }
                return definition;
            }
        }
        let mut definition = self.definition.clone();
        if effective.kind == HostKind::Antigravity {
            crate::schema::apply_tool_metadata(&mut definition, false, effective);
        }
        definition
    }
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
                spec.build_definition_with_capabilities(
                    host.for_tool(spec.name).inline_max_bytes,
                    command_execution_allowed,
                    env.edits.can_handoff(),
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

    #[tokio::test]
    async fn registered_sessions_own_source_coverage_and_ambiguous_reads_stay_unattributed() {
        use agyrs_outline::coverage::{Origin, recent};
        const ID: &str = "source-coverage-host";
        let root = normalize_lexical(
            &std::env::temp_dir().join(format!("agyrs-coverage-{}", std::process::id())),
        );
        std::fs::create_dir_all(&root).unwrap();
        let server =
            crate::protocol::CodeTools::new(register_tools_with_mode(None, false, None), true);
        server.sessions().register_workspace_session(&root, ID);
        for path in ["owned.rs", "ambiguous.rs"] {
            std::fs::write(root.join(path), "pub fn test_api() -> u32 { 42 }\n").unwrap();
            let requests = [
                (
                    "inspect",
                    json!({"path":path,"symbol":"test_api","mode":"static"}),
                ),
                (
                    "analyze",
                    json!({"action":"pack_context","paths":[path],"compress":"none"}),
                ),
                (
                    "read_slices",
                    json!({"slices":[{"path":path,"start_line":1,"end_line":1}]}),
                ),
            ];
            for (name, args) in requests {
                let result = server
                    .call(
                        name,
                        args.as_object().unwrap().clone(),
                        Some(root.clone()),
                        ToolCallOverrides::default(),
                    )
                    .await
                    .unwrap();
                assert!(!result.is_error, "{name}: {}", result.text);
            }
            server
                .sessions()
                .register_workspace_session(&root, "other-host");
        }
        let readings = recent(ID, &root);
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].path, "owned.rs");
        assert_eq!(
            readings[0].delivery.origins,
            [Origin::Inspect, Origin::PackContext, Origin::ReadSlices].into()
        );
        assert!(recent("other-host", &root).is_empty());
        assert!(recent("default", &root).is_empty());
        assert!(recent("", &root).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn analyze_lsp_status_action_and_schema_share_the_argument_action_list() {
        let argument_actions = agyrs_analyze::arguments::action_names().collect::<Vec<_>>();
        assert_eq!(ANALYZE_ACTIONS.as_slice(), argument_actions.as_slice());

        let schema = build_analyze_definition(4096);
        let actions = schema["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .expect("analyze action enum");
        assert!(actions.iter().any(|action| action == "lsp_status"));
        assert_eq!(
            schema["inputSchema"]["properties"]["language"]["type"],
            "string"
        );
        let args = json!({"action":"lsp_status"});
        assert!(crate::protocol::tool_needs_workspace_roots(
            "analyze",
            args.as_object().expect("analyze arguments")
        ));
    }

    #[tokio::test]
    async fn analyze_lsp_status_dispatch_returns_read_only_snapshot() {
        let cwd = normalize_lexical(&std::env::temp_dir().join(format!(
                "agyrs-analyze-lsp-status-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| duration.as_nanos())
            )));
        std::fs::create_dir_all(&cwd).expect("create test workspace");
        let output = dispatch_tool(
            "analyze",
            json!({"action":"lsp_status"}),
            cwd.clone(),
            ToolRuntimeConfig::default(),
            DispatchContext {
                analyzer: Arc::new(TreeSitterAstAnalyzer),
                edits: EditServices::default(),
                include_verification: false,
                call: ToolCallOverrides::default(),
            },
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert!(output.text.starts_with("LSP proxy:"), "{}", output.text);
        assert!(output.structured_content.is_some());
        let _ = std::fs::remove_dir_all(cwd);
    }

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

    #[test]
    fn definition_for_sets_codex_max_result_metadata_and_strips_antigravity_hints() {
        let tools = register_tools_with_mode(None, false, None);
        let read_slices = tools
            .iter()
            .find(|tool| tool.name == "read_slices")
            .expect("read_slices tool");
        let registered = HostProfile::resolve("");
        let codex = HostProfile {
            kind: HostKind::Codex,
            inline_max_bytes: 16_384,
        };
        let agy = HostProfile {
            kind: HostKind::Antigravity,
            inline_max_bytes: agyrs_core::limits::ANTIGRAVITY_INLINE_MAX_BYTES,
        };

        let codex_def = read_slices.definition_for(registered, codex);
        assert_eq!(
            codex_def["_meta"]["anthropic/maxResultSizeChars"],
            json!(codex.for_tool("read_slices").inline_max_bytes)
        );
        let agy_def = read_slices.definition_for(registered, agy);
        assert!(agy_def.get("_meta").is_none(), "{agy_def}");
    }
}
