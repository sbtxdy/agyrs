//! Public MCP tool schema definitions, single-source tool registry, and unified dispatch wiring.

use crate::edit_services::EditServices;
use crate::protocol::{RegisteredTool, ToolCallOverrides, extract_abs_targets_for_tool};
use agyrs_analyze::{
    MAX_CALLERS_PER_SYMBOL, MAX_DEP_GRAPH_DEPTH, MAX_DEP_GRAPH_PATHS, MAX_DIFF_IMPACT_PATHS,
    MIN_CALLERS_PER_SYMBOL, MIN_DEP_GRAPH_DEPTH, run_dep_graph, run_diff_impact,
};
use agyrs_core::limits::{
    DEFAULT_ANALYZE_MIN_MAX_CHARS, DEFAULT_OUTLINE_MIN_MAX_CHARS, DEFAULT_SEARCH_MIN_MAX_CHARS,
    DEFAULT_VERIFY_MAX_CHARS, DEFAULT_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS,
    MCP_CALL_BUDGET_SEC, MIN_VERIFY_MAX_CHARS, MIN_VERIFY_TIMEOUT_MS, compute_default_max_chars,
    compute_max_verify_chars_upper, resolve_inline_max_bytes,
};
use agyrs_core::paths::resolve_tool_cwd;
use agyrs_core::{AstAnalyzer, ToolOutput, ToolRuntimeConfig};
use agyrs_edits::MAX_EDITS_PER_CALL;
use agyrs_outline::{
    MAX_DIR_OUTLINE_FILES, MAX_OUTLINES, MAX_SLICE_CONTEXT_LINES, MAX_SLICE_RADIUS,
    MAX_SYMBOLS_FILTER, TreeSitterAstAnalyzer, run_quick_outline,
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

impl ToolSpec {
    /// Builds the tool definition adjusted for whether external command execution (`verify`) is enabled.
    pub fn build_definition_for(
        &self,
        inline_max_bytes: usize,
        command_execution_allowed: bool,
    ) -> Value {
        let mut def = (self.build_definition)(inline_max_bytes);
        if self.name == "apply_edits"
            && let Some(ann) = def.get_mut("annotations").and_then(Value::as_object_mut)
        {
            ann.insert(
                "openWorldHint".to_string(),
                Value::Bool(command_execution_allowed),
            );
        }
        def
    }
}

fn tool_annotations(read_only: bool) -> Value {
    tool_annotations_with_open_world(read_only, false)
}

fn tool_annotations_with_open_world(read_only: bool, open_world: bool) -> Value {
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": !read_only,
        "idempotentHint": read_only,
        "openWorldHint": open_world
    })
}

fn s_str(desc: impl Into<String>) -> Value {
    json!({ "type": "string", "description": desc.into() })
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
        "apply_edits" => {
            ctx.edits
                .apply(args, &cwd, cfg, ctx.analyzer, ctx.call)
                .await
        }
        "checkpoint" => ctx.edits.checkpoint(args, &cwd, cfg, ctx.call).await,
        "read_slices" => agyrs_outline::run_read_slices(args, &cwd, cfg).await,
        "quick_outline" => run_quick_outline(args, &cwd, cfg).await,
        "diff_impact" => run_diff_impact(args, &cwd, cfg, ctx.analyzer).await,
        "dep_graph" => run_dep_graph(args, &cwd, cfg, ctx.analyzer).await,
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
        name: "diff_impact",
        cli_subcommand: "diff-impact",
        read_only: true,
        build_definition: build_diff_impact_definition,
        extract_absolute_targets: |a| extract_abs_targets_for_tool("diff_impact", a),
    },
    ToolSpec {
        name: "dep_graph",
        cli_subcommand: "dep-graph",
        read_only: true,
        build_definition: build_dep_graph_definition,
        extract_absolute_targets: |a| extract_abs_targets_for_tool("dep_graph", a),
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
];

fn build_checkpoint_definition(inline_max_bytes: usize) -> Value {
    json!({
        "name":"checkpoint",
        "title":"Edit checkpoint",
        "description":format!("Mark, inspect or undo this resident session's edits since a checkpoint. {inline_max_bytes}B max."),
        "annotations":tool_annotations(false),
        "inputSchema":{"type":"object","required":["action"],"additionalProperties":false,"properties":{
            "cwd":s_str("Workspace used for the edits."),
            "action":s_enum(&["mark","list","diff","rollback"],"Checkpoint operation."),
            "label":s_str("Name for mark."),
            "target":s_str("Transaction ID, label, or 'last' (undo latest) for diff/rollback."),
            "paths":s_str_array(Some(1),500,"Optional path selection for diff or rollback."),
            "dry_run":s_bool("Preview rollback; default false."),
            "force":s_bool("Overwrite manual changes on rollback; default false.")
        }}
    })
}

fn build_read_slices_definition(inline_max_bytes: usize) -> Value {
    json!({
        "name": "read_slices",
        "title": "Read file slices",
        "description": format!("Read files, ranges, hits or exact symbols with edit revs. {inline_max_bytes}B max."),
        "annotations": tool_annotations(true),
        "inputSchema": {
            "type": "object", "required": ["slices"], "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root (optional for abs paths)."),
                "encoding": s_str("Decoder: auto (default), utf-8, utf-16le, utf-16be, gb18030, or gbk."),
                "max_chars": s_int(1, Some(inline_max_bytes), "Output budget."),
                "slices": {
                    "type":"array", "minItems":1, "maxItems":30,
                    "items": {
                        "type":"object", "required":["path"], "additionalProperties": false,
                        "description":"Path alone reads from line 1. Resume with start_line. Optional end_line, or use line/radius or symbol/context_lines.",
                        "properties": {
                            "path":{"type":"string"},
                            "start_line":{"type":"integer","minimum":1},
                            "end_line":{"type":"integer","minimum":1},
                            "line":{"type":"integer","minimum":1},
                            "radius":{"type":"integer","minimum":0,"maximum":MAX_SLICE_RADIUS,"default":8},
                            "symbol":s_str("Exact name, Parent::member or Parent.member."),
                            "context_lines":{"type":"integer","minimum":0,"maximum":MAX_SLICE_CONTEXT_LINES}
                        }
                    }
                }
            }
        }
    })
}

pub fn build_batch_search_definition(inline_max_bytes: usize) -> Value {
    let (min_max_chars, default_search_max_chars) =
        compute_default_max_chars(inline_max_bytes, DEFAULT_SEARCH_MIN_MAX_CHARS);
    json!({
        "name": "batch_search",
        "title": "Batch search",
        "description": format!(
            "Parallel text/regex/glob/git search; summary/kind/max_depth/word_boundary/enclosing/enclosing_role/exclude_comments/exclude_strings/encoding/with_stats. Default: content, max_results={DEFAULT_MAX_RESULTS}, max_chars={default_search_max_chars}/{inline_max_bytes}B; abs cwd."
        ),
        "annotations": tool_annotations(true),
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root (optional if all query paths are abs)."),
                "queries": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_QUERIES_PER_CALL,
                    "description": "1-20 parallel queries.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "type": s_enum(&["text", "regex", "glob", "git"], "Literal text, regex, filename glob, or read-only git."),
                            "pattern": s_str("Text/regex, glob pattern, or read-only git args (e.g. 'log -n 5')."),
                            "path": s_str("Subdir or file scope (relative or abs)."),
                            "glob": s_str("File filter glob (supports '!dir/' exclusions)."),
                            "kind": s_enum(&["file", "directory", "all"], "Entry kind for glob queries (default file)."),
                            "max_depth": s_int(MIN_MAX_DEPTH, Some(MAX_MAX_DEPTH), "Max dir depth (1-32)."),
                            "multiline": s_bool("Allow regex matches across newlines."),
                            "output_mode": s_enum(&["content", "files_with_matches", "count", "summary"], "Output shape (default content); summary/count for wide scans."),
                            "file_type": s_str("Language/extension filter (e.g. rs, ts, py)."),
                            "sort_by": s_enum(&["path", "mtime"], "Ordering (default path; mtime newest first)."),
                            "case_sensitive": s_bool("Case sensitivity (text/regex default true; glob default false)."),
                            "context_lines": s_int(0, Some(MAX_CONTEXT_LINES), "Context lines (0-10, default 0)."),
                            "max_results": s_int(MIN_MAX_RESULTS, Some(MAX_MAX_RESULTS), "Max matches per query (1-200, default 40)."),
                            "max_line_chars": s_int(MIN_MAX_LINE_CHARS, Some(MAX_MAX_LINE_CHARS), "Max chars per line (80-2000, default 240)."),
                            "include_ignored": s_bool("Include gitignored and hidden files."),
                            "with_stats": s_bool("Include file/match summary stats."),
                            "encoding": s_str("Decoder: auto (default), utf-8, utf-16le, utf-16be, gb18030, or gbk."),
                            "word_boundary": s_bool("Match whole ASCII identifier words only."),
                            "enclosing": s_bool("Annotate matches with enclosing AST symbol."),
                            "enclosing_role": s_enum(&["all", "def", "ref"], "Filter AST matches to all, def, or ref."),
                            "exclude_comments": s_bool("Skip matches inside comments."),
                            "exclude_strings": s_bool("Skip matches inside string literals.")
                        },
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
        "target": s_str("Exact text or regex to match in original file."),
        "end_target": s_str("Whole-line inclusive end anchor (target..end_target)."),
        "replacement": s_str("Replacement or inserted text (literal unless regex: true)."),
        "insert": s_enum(&["before", "after"], "Insert whole line(s) before/after target without replacing it."),
        "start_line": s_int(1, None, "1-based start line filter/disambiguator."),
        "end_line": s_int(1, None, "1-based inclusive end line filter."),
        "replace_all": s_bool("Replace all matches in range (default false, requires unique)."),
        "ignore_indentation": s_bool("Ignore leading whitespace and re-indent replacement."),
        "regex": s_bool("Regex target ($1/\\1 refs; incompatible with ignore_indentation)."),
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
    edit_item_props.insert(
        "path".to_string(),
        s_str("File path (relative to cwd or absolute)."),
    );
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
        s_str("Create file with full text (needs overwrite: true if exists)."),
    );
    edit_item_props.insert(
        "overwrite".to_string(),
        s_bool("Allow create to overwrite an existing file."),
    );
    edit_item_props.insert(
        "expected_rev".into(),
        s_str("12-hex rev; stale unique hunks auto-rebase unless strict_rev: true."),
    );
    edit_item_props.insert("patch".into(), s_str("Exact single-file unified diff."));
    edit_item_props.insert("delete".to_string(), s_bool("Delete the file at path."));
    edit_item_props.insert(
        "rename_to".to_string(),
        s_str("Destination path to rename/move file (combinable with edits)."),
    );
    json!({
        "name": "apply_edits",
        "title": "Apply atomic edits",
        "description": format!(
            "Atomic CAS edits. Use flat target+replacement, hunks[] or patch. end_target=whole-line range; insert=before|after (whole-line). verify ({DEFAULT_VERIFY_TIMEOUT_MS}ms/{default_verify_chars}c); {inline_max_bytes}B max."
        ),
        "annotations": tool_annotations_with_open_world(false, true),
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root; writes outside cwd rejected by default."),
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_EDITS_PER_CALL,
                    "description": format!("1-{MAX_EDITS_PER_CALL} file ops; flat target+replacement and hunks[] mutually exclusive."),
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": Value::Object(edit_item_props),
                        "required": ["path"]
                    }
                },
                "dry_run": s_bool("Validate and preview without modifying disk (skips verify)."),
                "best_effort": s_bool("Commit valid files even if others fail (default false, atomic)."),
                "show_diff": s_bool("Include unified diff in response."),
                "syntax_check": s_enum(&["off", "warn", "strict"], "Net-new Tree-sitter syntax gate (default warn)."),
                "rollback_on_verify_fail": s_bool("Roll back committed edits if verify fails (default false)."),
                "strict_rev": s_bool("Fail on stale expected_rev instead of rebasing unique hunks (default false)."),
                "verify": s_str("Post-commit check command (compact output; log_id if clipped)."),
                "verify_cwd": s_str("Working directory for verify (defaults to cwd)."),
                "verify_timeout_ms": s_int(MIN_VERIFY_TIMEOUT_MS as usize, Some(MAX_VERIFY_TIMEOUT_MS as usize), format!("Verify timeout ms (default {DEFAULT_VERIFY_TIMEOUT_MS}, max {MAX_VERIFY_TIMEOUT_MS}).")),
                "max_verify_chars": s_int(min_verify_chars, Some(max_verify_chars_upper), format!("Max verify output chars (default {default_verify_chars})."))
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
            "AST outlines for files (>800L; 32 langs; max {MAX_OUTLINES}) & dirs (names, max {MAX_DIR_OUTLINE_FILES}). view (auto|names|standard), kinds (fn,method,...), filter or symbols[] (Parent.member/Parent::member), exported_only, signatures (compact type fields), encoding. max_chars={default_outline_max_chars}/{inline_max_bytes}B; abs cwd."
        ),
        "annotations": tool_annotations(true),
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root (optional if all paths are abs)."),
                "paths": s_str_array(Some(1), MAX_OUTLINES, format!("1-{MAX_OUTLINES} file or dir paths (dirs expand up to {MAX_DIR_OUTLINE_FILES} files).")),
                "view": s_enum(&["auto", "names", "standard"], "Layout: auto (files=standard, dirs=names), names, or standard (line spans)."),
                "kinds": s_str("Comma-separated kinds (e.g. struct,enum,fn,method; method is separate from fn)."),
                "filter": s_str("Substring, /regex/, a|b, or Parent::member filter (exclusive with symbols)."),
                "symbols": s_str_array(Some(1), MAX_SYMBOLS_FILTER, format!("Up to {MAX_SYMBOLS_FILTER} exact names or Parent::member paths (exclusive with filter).")),
                "exported_only": s_bool("Include only exported/public symbols."),
                "signatures": s_bool("Include doc summaries, signatures, and compact type fields."),
                "encoding": s_str("Decoder: auto (default), utf-8, utf-16le, utf-16be, gb18030, or gbk."),
                "max_chars": s_int(min_max_chars, Some(inline_max_bytes), format!("Output char budget (default {default_outline_max_chars})."))
            },
            "required": ["paths"]
        }
    })
}

pub fn build_diff_impact_definition(inline_max_bytes: usize) -> Value {
    let (min_max_chars, default_max_chars) =
        compute_default_max_chars(inline_max_bytes, DEFAULT_ANALYZE_MIN_MAX_CHARS);
    json!({
        "name": "diff_impact",
        "title": "Git diff impact",
        "description": format!(
            "AST git diff summary (added/removed/modified symbols, [SIG CHANGED]) and cross-file caller blast radius. base: ref, a..b, a...b, or main...WORKTREE. Default: HEAD..WORKTREE, with_callers=true, max_chars={default_max_chars}/{inline_max_bytes}B; abs cwd."
        ),
        "annotations": tool_annotations(true),
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cwd": s_str("Git repo root (optional if all paths are abs)."),
                "base": s_str("Diff range: ref, a..b, a...b, or main...WORKTREE (default HEAD..WORKTREE)."),
                "staged": s_bool("Analyze staged index diff only (incompatible with base range)."),
                "paths": s_str_array(None, MAX_DIFF_IMPACT_PATHS, format!("Up to {MAX_DIFF_IMPACT_PATHS} path filters to scope analysis.")),
                "with_tests": s_bool("Append suggested test commands (default false)."),
                "with_callers": s_bool("Scan cross-file callers for breaking changes (default true)."),
                "max_callers_per_symbol": s_int(MIN_CALLERS_PER_SYMBOL, Some(MAX_CALLERS_PER_SYMBOL), "Max caller sites per symbol (1-30, default 8)."),
                "max_chars": s_int(min_max_chars, Some(inline_max_bytes), format!("Output char budget (default {default_max_chars})."))
            }
        }
    })
}

pub fn build_dep_graph_definition(inline_max_bytes: usize) -> Value {
    let (min_max_chars, default_max_chars) =
        compute_default_max_chars(inline_max_bytes, DEFAULT_ANALYZE_MIN_MAX_CHARS);
    json!({
        "name": "dep_graph",
        "title": "Module dependency graph",
        "description": format!(
            "Zero-LSP static module dep & rdep graph with cycle detection (TS/JS/Rust/Python/Go/C/C++/Vue/Svelte). Default: direction=both, depth=1, detect_cycles=true, max_chars={default_max_chars}/{inline_max_bytes}B; abs cwd."
        ),
        "annotations": tool_annotations(true),
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "cwd": s_str("Workspace root (optional if all paths are abs)."),
                "paths": s_str_array(Some(1), MAX_DEP_GRAPH_PATHS, format!("1-{MAX_DEP_GRAPH_PATHS} focus file or dir paths.")),
                "direction": s_enum(&["both", "deps", "rdeps"], "Graph direction: both (default), deps (outgoing), or rdeps (incoming)."),
                "depth": s_int(MIN_DEP_GRAPH_DEPTH, Some(MAX_DEP_GRAPH_DEPTH), "Traversal hop depth (1-5, default 1)."),
                "detect_cycles": s_bool("Run focus-scoped Tarjan cycle detection (default true)."),
                "include_external": s_bool("Include external package dependencies."),
                "max_chars": s_int(min_max_chars, Some(inline_max_bytes), format!("Output char budget (default {default_max_chars})."))
            },
            "required": ["paths"]
        }
    })
}

fn register_tool(
    spec: &'static ToolSpec,
    inline_max_bytes: usize,
    analyzer: Arc<dyn AstAnalyzer>,
    workspace_engine: &'static agyrs_core::workspace::WorkspaceEngine,
    plugin_root: Arc<Option<PathBuf>>,
    edits: EditServices,
) -> RegisteredTool {
    let config = ToolRuntimeConfig {
        inline_max_bytes,
        call_timeout_secs: MCP_CALL_BUDGET_SEC,
        workspace_engine: Some(workspace_engine),
    };
    RegisteredTool {
        name: spec.name.to_string(),
        definition: spec.build_definition_for(inline_max_bytes, edits.command_execution_allowed()),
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
                    workspace_engine: config.workspace_engine,
                };
                Box::pin(async move {
                    let proc_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                    let resolved = match resolve_tool_cwd(
                        &args,
                        default_root.as_deref(),
                        &proc_cwd,
                        pr.as_deref(),
                        spec.extract_absolute_targets,
                    ) {
                        Ok(p) => p,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let context = DispatchContext {
                        analyzer,
                        edits,
                        call: overrides,
                    };
                    dispatch_tool(
                        spec.name,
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
    let inline_max_bytes = resolve_inline_max_bytes(None);
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let workspace_engine = agyrs_core::workspace::WorkspaceEngine::global();
    let plugin_root = Arc::new(plugin_root);

    TOOL_SPECS
        .iter()
        .filter(|spec| {
            (!read_only || spec.read_only) && filter.is_none_or(|set| set.contains(spec.name))
        })
        .map(|spec| {
            register_tool(
                spec,
                inline_max_bytes,
                Arc::clone(&analyzer),
                workspace_engine,
                Arc::clone(&plugin_root),
                edits.clone(),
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
        let cfg = ToolRuntimeConfig::default();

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
                && sig_out.text.contains("lib.rs:legacy [removed]")
                && sig_out.text.contains("diff_impact"),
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
}
