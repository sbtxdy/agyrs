//! The analyze schema and per-action limits also used by scoped CLI help.

use super::ANALYZE_ACTIONS;
use crate::schema::{s_bool, s_enum, s_int, s_str, s_str_array, tool_annotations};
use agyrs_analyze::{
    MAX_CALLERS_PER_SYMBOL, MAX_DEP_GRAPH_DEPTH, MAX_DEP_GRAPH_PATHS, MAX_DIFF_IMPACT_PATHS,
    MAX_PACK_FILES, MAX_PACK_GLOBS, MAX_PACK_PATHS, MAX_REFS_PATHS, MAX_REFS_RESULTS,
    MAX_REPO_MAP_FILES, MAX_REPO_MAP_PATHS, MIN_CALLERS_PER_SYMBOL, MIN_DEP_GRAPH_DEPTH,
    MIN_PACK_FILES, MIN_REFS_RESULTS, MIN_REPO_MAP_FILES,
};
use serde_json::{Map, Value, json};

// `paths` serves multiple actions. The flat MCP schema accepts their union.
pub(crate) const ANALYZE_PATH_LIMITS: &[(&str, usize)] = &[
    ("diff_impact", MAX_DIFF_IMPACT_PATHS),
    ("affected_tests", MAX_DIFF_IMPACT_PATHS),
    ("dep_graph", MAX_DEP_GRAPH_PATHS),
    ("repo_map", MAX_REPO_MAP_PATHS),
    ("pack_context", MAX_PACK_PATHS),
    ("symbol_refs", MAX_REFS_PATHS),
    ("semantic_refs", MAX_REFS_PATHS),
    ("diagnostics", crate::lsp_tools::MAX_DIAG_PATHS),
];

pub(super) fn build_analyze_definition(inline_max_bytes: usize) -> Value {
    let max_paths = ANALYZE_PATH_LIMITS
        .iter()
        .map(|&(_, limit)| limit)
        .max()
        .expect("analyze actions with paths");
    let path_limits = ANALYZE_PATH_LIMITS
        .iter()
        .map(|(action, limit)| format!("{action} {limit}"))
        .collect::<Vec<_>>()
        .join(", ");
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
            s_str_array(
                None,
                max_paths,
                format!(
                    "Path limits: {path_limits}. diagnostics accepts files only. To restrict semantic_refs results, pass path for the target and paths for the scope."
                ),
            ),
        ),
        (
            "path",
            s_str("Target file (diagnostics, semantic_refs) or project (lsp_status)."),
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
            s_str("Defining file (task_context, symbol_refs, semantic_refs fallback)."),
        ),
        ("include_imports", s_bool("Include imports (symbol_refs).")),
        (
            "max_results",
            s_int(
                MIN_REFS_RESULTS,
                Some(MAX_REFS_RESULTS.max(crate::lsp_tools::MAX_RESULTS_CEILING)),
                "Max results (symbol_refs/diagnostics/semantic_refs).",
            ),
        ),
        (
            "focus",
            s_str_array(None, MAX_REPO_MAP_PATHS, "Focus seeds (repo_map)."),
        ),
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
                format!(
                    "Max files: repo_map {MIN_REPO_MAP_FILES}..={MAX_REPO_MAP_FILES}, pack_context {MIN_PACK_FILES}..={MAX_PACK_FILES}."
                ),
            ),
        ),
        ("exported_only", s_bool("Exported symbols only (repo_map).")),
        (
            "include",
            s_str_array(None, MAX_PACK_GLOBS, "Include globs (pack_context)."),
        ),
        (
            "exclude",
            s_str_array(None, MAX_PACK_GLOBS, "Exclude globs (pack_context)."),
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

#[cfg(test)]
mod tests {
    use super::*;
    use agyrs_analyze::{arguments, parse_pack_from_json, parse_repo_map_from_json};

    #[test]
    fn analyze_list_limits_match_the_parser_and_errors_name_the_offending_field() {
        let schema = build_analyze_definition(4096);
        let props = &schema["inputSchema"]["properties"];
        for (field, limit) in [
            ("focus", MAX_REPO_MAP_PATHS),
            ("include", MAX_PACK_GLOBS),
            ("exclude", MAX_PACK_GLOBS),
        ] {
            let parse = |items: Value| {
                let args = json!({(field): items});
                if field == "focus" {
                    parse_repo_map_from_json(&args).map(|_| ())
                } else {
                    parse_pack_from_json(&args).map(|_| ())
                }
            };
            assert_eq!(props[field]["maxItems"], limit, "{field}");
            parse(json!(vec!["src"; limit])).unwrap();
            let error = parse(json!(vec!["src"; limit + 1])).unwrap_err();
            assert!(
                error.text.contains(field) && error.text.contains(&limit.to_string()),
                "{error:?}"
            );
            for invalid in [json!(["src", ""]), json!(["src", null])] {
                let error = parse(invalid).unwrap_err();
                assert!(error.text.contains(&format!("{field}[1]")), "{error:?}");
            }
        }
    }

    #[test]
    fn analyze_shared_fields_advertise_the_union_and_document_each_action() {
        let schema = build_analyze_definition(4096);
        let props = &schema["inputSchema"]["properties"];
        let paths = &props["paths"];
        let description = paths["description"].as_str().unwrap();
        assert_eq!(
            paths["maxItems"],
            ANALYZE_PATH_LIMITS.iter().map(|&(_, n)| n).max().unwrap()
        );
        for action in arguments::action_names() {
            let uses_paths = arguments::fields(action).unwrap().contains(&"paths");
            let limit = ANALYZE_PATH_LIMITS.iter().find(|(name, _)| *name == action);
            assert_eq!(uses_paths, limit.is_some(), "{action}");
            if let Some((_, n)) = limit {
                assert!(
                    description.contains(&format!("{action} {n}")),
                    "{description}"
                );
            }
        }
        assert!(description.contains("diagnostics accepts files only"));
        assert!(description.contains("path for the target and paths for the scope"));

        let files = &props["max_files"];
        assert_eq!(files["minimum"], MIN_REPO_MAP_FILES.min(MIN_PACK_FILES));
        assert_eq!(files["maximum"], MAX_REPO_MAP_FILES.max(MAX_PACK_FILES));
        let description = files["description"].as_str().unwrap();
        for (action, min, max) in [
            ("repo_map", MIN_REPO_MAP_FILES, MAX_REPO_MAP_FILES),
            ("pack_context", MIN_PACK_FILES, MAX_PACK_FILES),
        ] {
            assert!(
                description.contains(&format!("{action} {min}..={max}")),
                "{description}"
            );
        }
    }
}
