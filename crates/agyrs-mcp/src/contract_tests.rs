//! Contract anti-drift tests ensuring MCP schemas, tool registry, CLI subcommands,
//! help text, and domain SSOT constants stay strictly synchronized.

use crate::cli::{EXTRA_CLI_SUBCOMMANDS, is_cli_subcommand, root_help_text, subcommand_help_text};
use crate::parse_tool_filter;
use crate::tools::{
    IPC_ONLY_CODE_TOOL_SPECS, TOOL_SPECS, register_default_tools, register_tools_with_mode,
};
use agyrs_core::limits::{DEFAULT_INLINE_MAX_BYTES, MAX_VERIFY_TIMEOUT_MS, MIN_VERIFY_TIMEOUT_MS};
use agyrs_edits::{CHECKPOINT_KEYS, MAX_EDITS_PER_CALL};
use agyrs_outline::MAX_OUTLINES;
use agyrs_search::{
    MAX_CONTEXT_LINES, MAX_MAX_DEPTH, MAX_MAX_LINE_CHARS, MAX_MAX_RESULTS, MAX_QUERIES_PER_CALL,
    MIN_MAX_DEPTH, MIN_MAX_LINE_CHARS, MIN_MAX_RESULTS, QUERY_KEYS, TOP_LEVEL_KEYS,
};
use serde_json::Value;
use std::collections::BTreeSet;

fn registered_schema_by_name(name: &str) -> Value {
    let tools = register_default_tools(None, None);
    let tool = tools
        .into_iter()
        .find(|t| t.name == name)
        .unwrap_or_else(|| panic!("tool '{name}' missing from register_default_tools"));
    tool.definition["inputSchema"].clone()
}

// Include resident-only options and fields requiring a handoff-capable host.
fn full_edit_schema(name: &str) -> Value {
    let spec = TOOL_SPECS.iter().find(|spec| spec.name == name).unwrap();
    let mut schema = spec.build_definition_for(DEFAULT_INLINE_MAX_BYTES, true);
    schema["inputSchema"].take()
}

fn schema_property_keys(schema: &Value) -> BTreeSet<String> {
    schema["properties"]
        .as_object()
        .expect("schema properties object")
        .keys()
        .cloned()
        .collect()
}

fn assert_schema_forbids_composite_keywords(tool_name: &str, path: &str, value: &Value) {
    match value {
        Value::Object(map) => {
            assert!(
                map.get("type").is_some_and(Value::is_string),
                "{tool_name} schema at {path} must declare a single type (including enum nodes)"
            );
            for forbidden in ["oneOf", "anyOf", "$ref"] {
                assert!(
                    !map.contains_key(forbidden),
                    "MCP tool '{tool_name}' schema at '{path}' must not use forbidden keyword '{forbidden}'"
                );
            }
            if map.get("type").and_then(Value::as_str) == Some("object") {
                assert_eq!(
                    map.get("additionalProperties"),
                    Some(&Value::Bool(false)),
                    "MCP tool '{tool_name}' object schema at '{path}' must set additionalProperties: false"
                );
            }
            if map.get("type").and_then(Value::as_str) == Some("array") {
                assert!(
                    map.get("items")
                        .and_then(Value::as_object)
                        .is_some_and(|items| !items.is_empty()),
                    "MCP tool '{tool_name}' array schema at '{path}' must declare a non-empty 'items' object (Gemini compatibility)"
                );
            }
            if let Some(props) = map.get("properties").and_then(Value::as_object) {
                for (key, prop) in props {
                    assert_schema_forbids_composite_keywords(
                        tool_name,
                        &format!("{path}.{key}"),
                        prop,
                    );
                    assert!(
                        !key.bytes().any(|b| b.is_ascii_uppercase()),
                        "MCP tool '{tool_name}' schema property '{path}.{key}' must be snake_case"
                    );
                }
            }
            for (key, child) in map {
                if key != "properties" {
                    assert_schema_forbids_composite_keywords(
                        tool_name,
                        &format!("{path}.{key}"),
                        child,
                    );
                }
            }
        }
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                let next_path = format!("{path}[{idx}]");
                assert_schema_forbids_composite_keywords(tool_name, &next_path, item);
            }
        }
        _ => {}
    }
}

#[test]
fn registry_tools_filter_and_cli_help_stay_aligned() {
    let registered = register_default_tools(None, None);
    let reg_names: Vec<&str> = registered.iter().map(|t| t.name.as_str()).collect();
    let spec_names: Vec<&str> = TOOL_SPECS.iter().map(|s| s.name).collect();
    assert_eq!(reg_names, spec_names);

    let all_csv = spec_names.join(",");
    let parsed_filter = parse_tool_filter(&all_csv).expect("all spec tools accepted by --tools");
    assert_eq!(parsed_filter.len(), spec_names.len());
    assert!(parse_tool_filter("nonexistent_tool").is_err());

    let root_help = root_help_text();
    let mcp_help = subcommand_help_text("mcp").expect("mcp help text");
    assert!(
        root_help.contains(&all_csv),
        "root help --tools list drifted from TOOL_SPECS ({all_csv})"
    );
    assert!(
        mcp_help.contains(&all_csv),
        "mcp help --tools list drifted from TOOL_SPECS ({all_csv})"
    );

    for spec in TOOL_SPECS {
        assert!(
            is_cli_subcommand(spec.cli_subcommand),
            "TOOL_SPECS cli_subcommand '{}' not in CLI_SUBCOMMANDS",
            spec.cli_subcommand
        );
        assert!(
            subcommand_help_text(spec.cli_subcommand).is_some(),
            "missing subcommand_help_text for '{}'",
            spec.cli_subcommand
        );
        assert!(
            root_help.contains(spec.cli_subcommand),
            "root help missing subcommand '{}'",
            spec.cli_subcommand
        );
    }

    for &sub in EXTRA_CLI_SUBCOMMANDS {
        if sub == "repo-map" {
            let retired = subcommand_help_text(sub).expect("missing retired repo-map help");
            assert!(retired.contains("repo-map") && retired.contains("retired"));
            continue;
        }
        assert!(
            root_help.contains(sub),
            "root help missing CLI subcommand '{sub}'"
        );
        if sub != "help" {
            assert!(
                subcommand_help_text(sub).is_some(),
                "missing subcommand_help_text for '{sub}'"
            );
        }
    }
    assert!(subcommand_help_text("session-start").is_some());
    assert!(subcommand_help_text("hook-pre-tool").is_some());
    assert!(subcommand_help_text("hook-post-tool").is_some());
    assert!(subcommand_help_text("hook-pre-invocation").is_some());
    assert!(root_help.contains("hook-pre-tool"));
    assert!(root_help.contains("hook-post-tool"));
    assert!(root_help.contains("hook-pre-invocation"));
}

#[test]
fn mcp_schema_bounds_match_domain_ssot_constants() {
    let search = registered_schema_by_name("batch_search");
    assert_eq!(
        search["properties"]["queries"]["maxItems"],
        MAX_QUERIES_PER_CALL
    );
    let q_props = &search["properties"]["queries"]["items"]["properties"];
    assert!(q_props["context_lines"].get("maximum").is_none());
    assert_eq!(q_props["context_lines"]["minimum"], 0);
    assert_eq!(q_props["max_results"]["minimum"], MIN_MAX_RESULTS);
    assert_eq!(q_props["max_results"]["maximum"], MAX_MAX_RESULTS);
    assert_eq!(q_props["max_line_chars"]["minimum"], MIN_MAX_LINE_CHARS);
    assert_eq!(q_props["max_line_chars"]["maximum"], MAX_MAX_LINE_CHARS);
    assert_eq!(q_props["max_depth"]["minimum"], MIN_MAX_DEPTH);
    assert_eq!(q_props["max_depth"]["maximum"], MAX_MAX_DEPTH);

    let edits = registered_schema_by_name("apply_edits");
    assert_eq!(edits["properties"]["edits"]["maxItems"], MAX_EDITS_PER_CALL);
    assert_eq!(edits["properties"]["verify"]["type"], "string");
    assert_eq!(edits["properties"]["verify_cwd"]["type"], "string");
    assert_eq!(edits["properties"]["strict_rev"]["type"], "boolean");
    let pre = &edits["properties"]["preverify"]["properties"];
    assert_eq!(pre["inputs"]["minItems"], 1);
    assert_eq!(pre["inputs"]["maxItems"], agyrs_edits::MAX_PREVERIFY_FILES);
    assert_eq!(pre["timeout_ms"]["minimum"], MIN_VERIFY_TIMEOUT_MS);
    assert_eq!(pre["timeout_ms"]["maximum"], MAX_VERIFY_TIMEOUT_MS);
    assert_eq!(
        edits["properties"]["verify_timeout_ms"]["minimum"],
        MIN_VERIFY_TIMEOUT_MS
    );
    assert_eq!(
        edits["properties"]["verify_timeout_ms"]["maximum"],
        MAX_VERIFY_TIMEOUT_MS
    );

    let outline = registered_schema_by_name("quick_outline");
    assert_eq!(outline["properties"]["paths"]["maxItems"], MAX_OUTLINES);
    assert_eq!(
        outline["properties"]["symbols"]["maxItems"],
        agyrs_outline::MAX_SYMBOLS_FILTER
    );

    for spec in TOOL_SPECS {
        let def = (spec.build_definition)(DEFAULT_INLINE_MAX_BYTES);
        assert_eq!(def["name"], spec.name);
        assert!(
            def["description"]
                .as_str()
                .is_some_and(|d| d.contains(&format!("{DEFAULT_INLINE_MAX_BYTES}B"))),
            "description for '{}' should advertise inline_max_bytes",
            spec.name
        );
    }
}

fn assert_schema_props_documented_in_help(
    tool_name: &str,
    subcommand: &str,
    schema_obj: &Value,
    prop_to_help_tokens: &[(&str, &str)],
) {
    let actual_keys = schema_property_keys(schema_obj);
    let mapped_keys: BTreeSet<String> = prop_to_help_tokens
        .iter()
        .map(|(k, _)| (*k).to_string())
        .collect();
    assert_eq!(
        actual_keys, mapped_keys,
        "MCP schema properties for '{tool_name}' drifted from CLI/help mapping"
    );

    let help = subcommand_help_text(subcommand)
        .unwrap_or_else(|| panic!("missing help text for '{subcommand}'"));
    for &(prop, token) in prop_to_help_tokens {
        assert!(
            help.contains(token),
            "CLI help for '{subcommand}' missing flag/token '{token}' corresponding to MCP field '{tool_name}.{prop}'"
        );
    }
}

#[test]
fn mcp_schema_fields_are_covered_by_cli_help() {
    assert_schema_props_documented_in_help(
        "changes",
        "changes",
        &registered_schema_by_name("changes"),
        &[
            ("cwd", "--cwd"),
            ("target", "--target"),
            ("session_id", "--session-id"),
            ("result_offset", "--result-offset"),
            ("expected_rev", "--expected-rev"),
            ("resume", "--resume"),
            ("read_coverage", "--read-coverage"),
        ],
    );
    assert_schema_props_documented_in_help(
        "checkpoint",
        "checkpoint",
        &registered_schema_by_name("checkpoint"),
        &[
            ("action", "mark"),
            ("cwd", "--cwd"),
            ("target", "TARGET"),
            ("paths", "--path"),
            ("dry_run", "--dry-run"),
            ("plan_rev", "--plan-rev"),
            ("force", "--force"),
            ("label", "LABEL"),
            ("session_id", "--session-id"),
        ],
    );
    let slices = registered_schema_by_name("read_slices");
    assert_schema_props_documented_in_help(
        "read_slices",
        "read",
        &slices,
        &[
            ("cwd", "--cwd"),
            ("slices", "--json-stdin"),
            ("dedup", "--dedup"),
            ("session_id", "--session-id"),
            ("since_rev", "--since-rev"),
            ("encoding", "--encoding"),
            ("max_chars", "--max-chars"),
            ("skeleton_fallback", "--skeleton-fallback"),
            ("preview_lines", "--preview-lines"),
        ],
    );

    let search = registered_schema_by_name("batch_search");
    assert_schema_props_documented_in_help(
        "batch_search",
        "search",
        &search,
        &[
            ("cwd", "--cwd"),
            ("queries", "--json-stdin"),
            ("result_offset", "result_offset"),
            ("expected_rev", "expected_rev"),
            ("max_chars", "--max-chars"),
        ],
    );
    assert_schema_props_documented_in_help(
        "batch_search.queries[]",
        "search",
        &search["properties"]["queries"]["items"],
        &[
            ("type", "--type"),
            ("pattern", "<PATTERN>"),
            ("language", "--language"),
            ("path", "--path"),
            ("glob", "--glob"),
            ("kind", "--kind"),
            ("max_depth", "--max-depth"),
            ("multiline", "--multiline"),
            ("output_mode", "--mode"),
            ("file_type", "--file-type"),
            ("sort_by", "--sort"),
            ("case_sensitive", "--case-sensitive"),
            ("context_lines", "--context"),
            ("max_results", "--max-results"),
            ("max_line_chars", "--max-line-chars"),
            ("include_ignored", "--include-ignored"),
            ("with_stats", "--with-stats"),
            ("encoding", "--encoding"),
            ("word_boundary", "--word"),
            ("enclosing", "--enclosing"),
            ("enclosing_role", "--role"),
            ("exclude_comments", "--no-comments"),
            ("exclude_tests", "--exclude-tests"),
            ("definition_body", "--definition-body"),
            ("exclude_strings", "--no-strings"),
        ],
    );

    let edits = full_edit_schema("apply_edits");
    assert_schema_props_documented_in_help(
        "apply_edits",
        "apply",
        &edits,
        &[
            ("cwd", "--cwd"),
            ("edits", "--json-stdin"),
            ("dry_run", "--dry-run"),
            ("plan_id", "--plan-id"),
            (
                "preverify",
                "Only resident MCP apply_edits accepts preverify",
            ),
            ("candidate_id", "preverify and candidate_id"),
            ("preview_format", "--preview-format"),
            ("auto_mark", "--auto-mark"),
            ("best_effort", "--best-effort"),
            ("show_diff", "--show-diff"),
            ("format", "--format"),
            ("syntax_check", "--syntax-check"),
            ("rollback_on_verify_fail", "--rollback-on-verify-fail"),
            ("strict_rev", "--strict-rev"),
            ("verify", "--verify"),
            ("verify_record", "--verify-record"),
            ("verify_cwd", "--verify-cwd"),
            ("verify_timeout_ms", "--verify-timeout-ms"),
            ("verify_shell", "--verify-shell"),
            ("verify_foreground_wait_ms", "--verify-foreground-wait-ms"),
            ("max_verify_chars", "--max-verify-chars"),
            ("session_id", "--session-id"),
        ],
    );

    let analyze = registered_schema_by_name("analyze");
    assert_schema_props_documented_in_help(
        "analyze",
        "analyze",
        &analyze,
        &[
            ("action", "--action"),
            ("query", "--query"),
            ("patch", "--patch"),
            ("since_rev", "--since-rev"),
            ("history_impact", "--history-impact"),
            ("cwd", "--cwd"),
            ("paths", "--path"),
            ("path", "--path"),
            ("language", "--language"),
            ("line", "--line"),
            ("character", "--character"),
            ("include_declaration", "--include-declaration"),
            ("severity", "--severity"),
            ("base", "--base"),
            ("staged", "--staged"),
            ("with_callers", "--with-callers"),
            ("with_tests", "--with-tests"),
            ("max_callers_per_symbol", "--max-callers"),
            ("direction", "--direction"),
            ("depth", "--depth"),
            ("detect_cycles", "--cycles"),
            ("include_external", "--external"),
            ("exclude_tests", "--exclude-tests"),
            ("symbol", "--symbol"),
            ("def_file", "--def-file"),
            ("include_imports", "--imports"),
            ("max_results", "--max-results"),
            ("diff", "--diff"),
            ("max_files", "--max-files"),
            ("include", "--include"),
            ("exclude", "--exclude"),
            ("from_deps", "--from-deps"),
            ("include_rdeps", "--include-rdeps"),
            ("compress", "--compress"),
            ("line_numbers", "--line-numbers"),
            ("max_chars", "--max-chars"),
        ],
    );

    let outline = registered_schema_by_name("quick_outline");
    assert_schema_props_documented_in_help(
        "quick_outline",
        "outline",
        &outline,
        &[
            ("cwd", "--cwd"),
            ("paths", "<PATHS...>"),
            ("view", "--view"),
            ("kinds", "--kinds"),
            ("filter", "--filter"),
            ("symbols", "--symbol"),
            ("exported_only", "--exported"),
            ("signatures", "--signatures"),
            ("encoding", "--encoding"),
            ("max_chars", "--max-chars"),
        ],
    );

    assert_schema_props_documented_in_help(
        "inspect",
        "inspect",
        &registered_schema_by_name("inspect"),
        &[
            ("cwd", "--cwd"),
            ("symbol", "--symbol"),
            ("path", "--path"),
            ("line", "--line"),
            ("character", "--character"),
            ("max_results", "--max-results"),
            ("max_chars", "--max-chars"),
            ("warmup", "--warmup"),
            ("mode", "--mode"),
            ("timeout_ms", "--timeout-ms"),
            ("type_hints", "--type-hints"),
        ],
    );
    assert_schema_props_documented_in_help(
        "code_actions",
        "code-actions",
        &registered_schema_by_name("code_actions"),
        &[
            ("cwd", "--cwd"),
            ("symbol", "--symbol"),
            ("path", "--path"),
            ("line", "--line"),
            ("character", "--character"),
            ("action_id", "--action-id"),
            ("max_chars", "--max-chars"),
            ("dry_run", "--dry-run"),
            ("session_id", "--session-id"),
        ],
    );
    let rename = full_edit_schema("rename_symbol");
    assert_schema_props_documented_in_help(
        "rename_symbol",
        "rename-symbol",
        &rename,
        &[
            ("cwd", "--cwd"),
            ("path", "--path"),
            ("line", "--line"),
            ("character", "--character"),
            ("symbol", "--symbol"),
            ("new_name", "--new-name"),
            ("dry_run", "--dry-run"),
            ("show_diff", "--show-diff"),
            ("strict_rev", "--strict-rev"),
            ("auto_mark", "--auto-mark"),
            ("rollback_on_verify_fail", "--rollback-on-verify-fail"),
            ("plan_id", "--plan-id"),
            ("syntax_check", "--syntax-check"),
            ("verify", "--verify"),
            ("verify_cwd", "--verify-cwd"),
            ("verify_shell", "--verify-shell"),
            ("verify_foreground_wait_ms", "--verify-foreground-wait-ms"),
            ("verify_timeout_ms", "--verify-timeout-ms"),
            ("max_verify_chars", "--max-verify-chars"),
            ("session_id", "--session-id"),
        ],
    );
}

#[test]
fn all_tools_infer_cwd_from_absolute_targets_when_process_cwd_is_unsafe() {
    use agyrs_core::paths::resolve_tool_cwd;
    use serde_json::json;

    let temp_root = std::env::temp_dir().join(format!("agy-cwd-infer-{}", std::process::id()));
    let sub_a = temp_root.join("pkg-a");
    let sub_b = temp_root.join("pkg-b");
    let plugin_dir = temp_root.join("plugin-install");
    std::fs::create_dir_all(&sub_a).expect("mkdir sub_a");
    std::fs::create_dir_all(&sub_b).expect("mkdir sub_b");
    std::fs::create_dir_all(&plugin_dir).expect("mkdir plugin_dir");
    let file_a = sub_a.join("a.rs");
    let file_b = sub_b.join("b.rs");
    std::fs::write(&file_a, "fn a() {}\n").expect("write a.rs");
    std::fs::write(&file_b, "fn b() {}\n").expect("write b.rs");

    let extractor_by = |name: &str| {
        TOOL_SPECS
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.extract_absolute_targets)
            .or_else(|| {
                IPC_ONLY_CODE_TOOL_SPECS
                    .iter()
                    .find(|s| s.name == name)
                    .map(|s| s.extract_absolute_targets)
            })
            .expect("tool or ipc spec")
    };

    let cases = [
        (
            "batch_search",
            json!({ "queries": [{ "type": "text", "pattern": "a", "path": file_a }, { "type": "text", "pattern": "b", "path": file_b }] }),
        ),
        (
            "apply_edits",
            json!({ "edits": [{ "path": file_a, "hunks": [] }, { "path": file_b, "hunks": [] }] }),
        ),
        (
            "read_slices",
            json!({"slices":[{"path":file_a,"line":1},{"path":file_b,"line":1}]}),
        ),
        ("quick_outline", json!({ "paths": [file_a, file_b] })),
        ("diff_impact", json!({ "paths": [file_a, file_b] })),
        ("dep_graph", json!({ "paths": [file_a, file_b] })),
        ("affected_tests", json!({ "paths": [file_a, file_b] })),
        (
            "symbol_refs",
            json!({ "symbol": "a", "def_file": file_a, "paths": [file_b] }),
        ),
        ("pack_context", json!({ "paths": [file_a, file_b] })),
        (
            "analyze",
            json!({ "action": "symbol_refs", "symbol": "a", "def_file": file_a, "paths": [file_b] }),
        ),
        (
            "rename_symbol",
            json!({ "path": file_a, "new_name": "renamed", "verify": "cargo test", "verify_cwd": file_b }),
        ),
        ("diagnostics", json!({ "paths": [file_a, file_b] })),
        (
            "semantic_refs",
            json!({ "path": file_a, "def_file": file_b }),
        ),
        ("lsp_status", json!({ "path": temp_root })),
    ];

    for (name, payload) in cases {
        let map = payload.as_object().expect("object");
        let inferred = resolve_tool_cwd(
            map,
            None,
            &plugin_dir,
            Some(&plugin_dir),
            extractor_by(name),
        )
        .unwrap_or_else(|e| panic!("expected cwd inference for {name}, got: {e}"));
        assert_eq!(
            inferred, temp_root,
            "common ancestor cwd mismatch for {name}"
        );
    }

    // Single absolute file target in lsp_status infers its parent directory safely.
    let lsp_file_args = json!({ "path": file_a });
    for tool in ["lsp_status", "inspect", "code_actions", "trace"] {
        let lsp_inferred = resolve_tool_cwd(
            lsp_file_args.as_object().expect("obj"),
            None,
            &plugin_dir,
            Some(&plugin_dir),
            extractor_by(tool),
        )
        .expect("absolute file path should infer parent dir");
        assert_eq!(lsp_inferred, sub_a);
    }

    // Relative path in dep_graph must still require explicit cwd under unsafe process_cwd.
    let rel_args = json!({ "paths": ["pkg-a/a.rs"] });
    let err = resolve_tool_cwd(
        rel_args.as_object().expect("obj"),
        None,
        &plugin_dir,
        Some(&plugin_dir),
        extractor_by("dep_graph"),
    )
    .expect_err("relative dep_graph target must not infer unsafe cwd");
    assert!(err.contains("'cwd' is required"));

    // diff_impact with empty paths cannot infer cwd.
    let empty_args = json!({});
    let err2 = resolve_tool_cwd(
        empty_args.as_object().expect("obj"),
        None,
        &plugin_dir,
        Some(&plugin_dir),
        extractor_by("diff_impact"),
    )
    .expect_err("empty diff_impact args must require cwd");
    assert!(err2.contains("'cwd' is required"));

    let _ = std::fs::remove_dir_all(&temp_root);
}

#[test]
fn tool_needs_workspace_roots_covers_every_root_consuming_tool_and_aligns_with_specs() {
    use crate::protocol::tool_needs_workspace_roots;
    use serde_json::{Map, json};

    let all_specs: BTreeSet<&str> = TOOL_SPECS
        .iter()
        .map(|spec| spec.name)
        .chain(IPC_ONLY_CODE_TOOL_SPECS.iter().map(|spec| spec.name))
        .collect();
    // Independent expectation list so removing a tool from `tool_metadata` cannot silently pass.
    let expected_direct: BTreeSet<&str> = [
        "apply_edits",
        "read_slices",
        "checkpoint",
        "changes",
        "rename_symbol",
        "inspect",
        "trace",
        "code_actions",
        "diagnostics",
        "semantic_refs",
        "lsp_status",
    ]
    .into_iter()
    .collect();

    for name in &expected_direct {
        assert!(
            all_specs.contains(name),
            "expected workspace-roots tool '{name}' missing from TOOL_SPECS / IPC_ONLY_CODE_TOOL_SPECS"
        );
    }

    let empty = Map::new();
    let actual_direct: BTreeSet<&str> = all_specs
        .iter()
        .copied()
        .filter(|name| tool_needs_workspace_roots(name, &empty))
        .collect();
    assert_eq!(
        actual_direct, expected_direct,
        "tool_needs_workspace_roots direct-tool set drifted from expected root consumers"
    );

    let analyze_schema = registered_schema_by_name("analyze");
    assert_eq!(
        analyze_schema["properties"]["max_chars"]["minimum"].as_u64(),
        Some(64),
        "analyze max_chars minimum must match LSP floor (64)"
    );
    let analyze_actions: Vec<&str> = analyze_schema["properties"]["action"]["enum"]
        .as_array()
        .expect("analyze.action enum")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let expected_analyze: BTreeSet<&str> = ["diagnostics", "semantic_refs", "lsp_status"]
        .into_iter()
        .collect();
    let actual_analyze: BTreeSet<&str> = analyze_actions
        .iter()
        .copied()
        .filter(|action| {
            let args = json!({ "action": action });
            tool_needs_workspace_roots("analyze", args.as_object().expect("object"))
        })
        .collect();
    assert_eq!(
        actual_analyze, expected_analyze,
        "tool_needs_workspace_roots analyze-action set drifted"
    );

    for spec in TOOL_SPECS {
        if !spec.read_only {
            assert!(
                tool_needs_workspace_roots(spec.name, &empty),
                "mutating tool '{}' must require workspace roots",
                spec.name
            );
        }
    }
}

#[test]
fn analyze_actions_match_the_static_dispatcher_and_lsp_adapters() {
    let schema = registered_schema_by_name("analyze");
    let actions = schema["properties"]["action"]["enum"].as_array().unwrap();
    let help = subcommand_help_text("analyze").unwrap();
    let expected = agyrs_analyze::STATIC_ANALYZE_ACTIONS
        .iter()
        .copied()
        .chain(["diagnostics", "semantic_refs", "lsp_status"])
        .collect::<BTreeSet<_>>();
    assert_eq!(actions.len(), expected.len());
    for action in expected {
        assert!(actions.iter().any(|name| name == action), "{action}");
        assert!(help.contains(action), "{action}");
    }
}

#[test]
fn inline_semantic_tools_advertise_the_active_character_budget() {
    use agyrs_core::limits::{ANTIGRAVITY_INLINE_MAX_BYTES, MAX_INLINE_MAX_BYTES};

    for name in ["inspect", "trace", "code_actions", "analyze"] {
        let spec = TOOL_SPECS.iter().find(|spec| spec.name == name).unwrap();
        for bytes in [
            ANTIGRAVITY_INLINE_MAX_BYTES,
            16 * 1024,
            MAX_INLINE_MAX_BYTES,
        ] {
            let schema = spec.build_definition_for(bytes, true);
            let chars = &schema["inputSchema"]["properties"]["max_chars"];
            assert_eq!(chars["minimum"], 64, "{name}");
            assert_eq!(chars["maximum"], bytes, "{name}");
        }
    }
}

#[tokio::test]
async fn inline_semantic_tools_validate_against_the_call_budget_before_target_lookup() {
    use crate::protocol::ToolCallOverrides;
    use serde_json::json;

    let tools = register_default_tools(None, None);
    let bytes = 4096;
    for (name, action) in [
        ("inspect", None),
        ("trace", None),
        ("code_actions", None),
        ("analyze", Some("diagnostics")),
        ("analyze", Some("semantic_refs")),
    ] {
        let tool = tools.iter().find(|tool| tool.name == name).unwrap();
        for chars in [63, 64, bytes, bytes + 1] {
            // Invalid selectors stop valid budgets before any LSP startup or write.
            let args = match action {
                Some(action) => json!({"action":action, "path":"invalid\nfile", "max_chars":chars}),
                None => json!({"symbol":"", "path":"", "max_chars":chars}),
            };
            let out = (tool.handler)(
                args.as_object().unwrap().clone(),
                Some(std::env::temp_dir()),
                ToolCallOverrides {
                    inline_max_bytes: Some(bytes),
                    ..Default::default()
                },
            )
            .await;
            assert!(out.is_error, "{name}: {}", out.text);
            assert_eq!(
                out.text.contains("'max_chars' must be between 64 and 4096"),
                !(64..=bytes).contains(&chars),
                "{name} {action:?} max_chars={chars}: {}",
                out.text
            );
        }
    }
}

#[tokio::test]
async fn semantic_cli_rejects_over_budget_flags_and_json_before_dispatch() {
    for (command, action) in [
        ("diagnostics", None),
        ("semantic-refs", None),
        ("analyze", Some("diagnostics")),
        ("analyze", Some("semantic_refs")),
        ("inspect", None),
        ("trace", None),
        ("code-actions", None),
    ] {
        let mut args = vec!["--max-bytes".to_owned(), "4096".to_owned()];
        if let Some(action) = action {
            args.extend(["--action".to_owned(), action.to_owned()]);
        }
        let mut flags = args.clone();
        flags.extend(["--max-chars".to_owned(), "4097".to_owned()]);
        args.extend(["--no-ipc".to_owned(), "--json-stdin".to_owned()]);
        for (argv, stdin) in [(&flags, None), (&args, Some(r#"{"max_chars":4097}"#))] {
            let out = crate::cli::run_cli_subcommand(command, argv, stdin).await;
            assert_eq!(out.exit_code, 2, "{command} {argv:?}: {out:?}");
            assert!(
                out.stderr
                    .contains("'max_chars' must be between 64 and 4096"),
                "{command} {argv:?}: {out:?}"
            );
        }
    }
}

#[test]
fn mcp_schema_byte_budgets_stay_bounded() {
    let tools = register_default_tools(None, None);
    assert_eq!(tools.len(), 12);
    // Keep the same schema budgets even when a tool moves to on-demand discovery.
    let ceilings: &[(&str, usize)] = &[
        ("batch_search", 3_800),
        ("apply_edits", 4_700),
        ("quick_outline", 2_400),
        ("read_slices", 1_700),
    ];

    let mut total_bytes = 0usize;
    for &(name, ceiling) in ceilings {
        let tool = tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("tool '{name}' missing from registry"));
        let compact = serde_json::to_string(&tool.definition).expect("serialize tool definition");
        let bytes = compact.len();
        assert!(
            bytes <= ceiling,
            "MCP tool '{name}' definition bloated to {bytes}B (ceiling {ceiling}B)"
        );
        total_bytes += bytes;
    }

    assert!(
        total_bytes <= 11_500,
        "Combined schema bytes bloated to {total_bytes}B (ceiling 11500B)"
    );
}

#[test]
fn mcp_tools_expose_complete_annotations_and_read_only_filter() {
    let all_tools = register_default_tools(None, None);
    for spec in TOOL_SPECS {
        let tool = all_tools
            .iter()
            .find(|t| t.name == spec.name)
            .unwrap_or_else(|| panic!("tool '{}' missing", spec.name));
        let ann = tool.definition["annotations"]
            .as_object()
            .unwrap_or_else(|| panic!("tool '{}' missing annotations object", spec.name));
        for key in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                ann.get(key).and_then(Value::as_bool).is_some(),
                "tool '{}' missing boolean annotation '{}'",
                spec.name,
                key
            );
        }
        assert_eq!(
            ann["readOnlyHint"].as_bool(),
            Some(spec.read_only),
            "ToolSpec.read_only drifted from annotations.readOnlyHint for '{}'",
            spec.name
        );
        if spec.read_only {
            assert_eq!(ann["destructiveHint"].as_bool(), Some(false));
            assert_eq!(ann["idempotentHint"].as_bool(), Some(true));
        } else {
            assert_eq!(ann["destructiveHint"].as_bool(), Some(true));
            assert_eq!(ann["idempotentHint"].as_bool(), Some(false));
        }
    }

    let ro_tools = register_tools_with_mode(None, true, None);
    let ro_names: Vec<&str> = ro_tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        ro_names,
        vec![
            "batch_search",
            "quick_outline",
            "read_slices",
            "analyze",
            "inspect",
            "trace",
            "verify_delta",
            "changes"
        ]
    );
    assert!(!ro_names.contains(&"apply_edits"));

    let with_exec = crate::tools::register_tools_with_services(
        None,
        false,
        None,
        crate::edit_services::EditServices::default().with_command_execution(true),
    );
    let without_exec = crate::tools::register_tools_with_services(
        None,
        false,
        None,
        crate::edit_services::EditServices::default().with_command_execution(false),
    );
    for name in ["apply_edits", "rename_symbol"] {
        let full = &with_exec
            .iter()
            .find(|tool| tool.name == name)
            .expect("full edit tool")
            .definition;
        let restricted = &without_exec
            .iter()
            .find(|tool| tool.name == name)
            .expect("restricted edit tool")
            .definition;
        assert_eq!(full["annotations"]["openWorldHint"], true);
        assert_eq!(restricted["annotations"]["openWorldHint"], false);
        let mut expected = full["inputSchema"].clone();
        let properties = expected["properties"].as_object_mut().unwrap();
        assert!(
            !properties.contains_key("verify_foreground_wait_ms"),
            "{name} has no job backend"
        );
        for key in [
            "verify",
            "verify_cwd",
            "verify_shell",
            "verify_timeout_ms",
            "max_verify_chars",
            "rollback_on_verify_fail",
        ] {
            assert!(properties.remove(key).is_some(), "{name}.{key}");
        }
        if name == "apply_edits" {
            for key in [
                "format",
                "preview_format",
                "verify_record",
                "preverify",
                "candidate_id",
            ] {
                assert!(properties.remove(key).is_some(), "{name}.{key}");
            }
        }
        assert_eq!(restricted["inputSchema"], expected, "{name}");
        let description = restricted["description"].as_str().unwrap();
        assert!(!description.contains("verify"), "{description}");
    }
}

#[test]
fn apply_edits_cwd_inference_ignores_null_rename_to() {
    use agyrs_core::paths::resolve_tool_cwd;
    use serde_json::json;

    let temp_root =
        std::env::temp_dir().join(format!("agy-cwd-infer-null-ren-{}", std::process::id()));
    let sub_a = temp_root.join("pkg-a");
    let sub_b = temp_root.join("pkg-b");
    let plugin_dir = temp_root.join("plugin-install");
    std::fs::create_dir_all(&sub_a).expect("mkdir sub_a");
    std::fs::create_dir_all(&sub_b).expect("mkdir sub_b");
    std::fs::create_dir_all(&plugin_dir).expect("mkdir plugin_dir");
    let file_a = sub_a.join("a.rs");
    let file_b = sub_b.join("b.rs");
    std::fs::write(&file_a, "fn a() {}\n").expect("write a.rs");
    std::fs::write(&file_b, "fn b() {}\n").expect("write b.rs");

    let apply_spec = TOOL_SPECS
        .iter()
        .find(|s| s.name == "apply_edits")
        .expect("apply_edits spec");

    let null_rename_payload = json!({
        "edits": [
            { "path": file_a, "hunks": [], "rename_to": null },
            { "path": file_b, "hunks": [], "rename_to": null }
        ]
    });
    let inferred = resolve_tool_cwd(
        null_rename_payload.as_object().expect("obj"),
        None,
        &plugin_dir,
        Some(&plugin_dir),
        apply_spec.extract_absolute_targets,
    )
    .expect("rename_to: null must not break absolute cwd inference");
    assert_eq!(inferred, temp_root);

    let abs_rename_payload = json!({
        "edits": [
            { "path": file_a, "rename_to": sub_b.join("moved.rs") }
        ]
    });
    let inferred_abs = resolve_tool_cwd(
        abs_rename_payload.as_object().expect("obj"),
        None,
        &plugin_dir,
        Some(&plugin_dir),
        apply_spec.extract_absolute_targets,
    )
    .expect("absolute rename_to should infer common ancestor cwd");
    assert_eq!(inferred_abs, temp_root);

    let rel_rename_payload = json!({
        "edits": [
            { "path": file_a, "rename_to": "pkg-b/moved.rs" }
        ]
    });
    let err = resolve_tool_cwd(
        rel_rename_payload.as_object().expect("obj"),
        None,
        &plugin_dir,
        Some(&plugin_dir),
        apply_spec.extract_absolute_targets,
    )
    .expect_err("relative rename_to must still require explicit cwd");
    assert!(err.contains("'cwd' is required"));

    let _ = std::fs::remove_dir_all(&temp_root);
}

#[test]
fn tool_descriptions_and_cli_help_advertise_updated_contracts() {
    let tools = register_default_tools(None, None);
    let desc_of = |name: &str| -> String {
        tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("tool '{name}' missing"))
            .definition["description"]
            .as_str()
            .expect("description string")
            .to_string()
    };

    let search_desc = desc_of("batch_search");
    assert!(search_desc.contains("max_depth"));
    assert!(search_desc.contains("queries[].output_mode"));

    let apply_desc = desc_of("apply_edits");
    assert!(apply_desc.contains("end_target=whole-line range"));
    assert!(apply_desc.contains("insert=before|after (whole-line)"));
    let apply_help = subcommand_help_text("apply").expect("apply help");
    assert!(apply_help.contains("whole-line"));

    let diff_help = subcommand_help_text("diff-impact").expect("diff-impact help");
    for token in [
        "a..b",
        "a...b",
        "main...WORKTREE",
        "--base",
        "--staged",
        "--cached",
        "--with-callers",
        "--with-tests",
        "--no-callers",
        "--max-callers",
        "--cwd",
        "--max-chars",
        "--max-bytes",
        "--timeout",
        "--json-file",
        "--json-stdin",
        "--no-ipc",
        "1..=30",
        "1..=600",
    ] {
        assert!(
            diff_help.contains(token),
            "diff-impact help missing '{token}': {diff_help}"
        );
    }

    assert!(diff_help.contains("--base HEAD"));
    assert!(!diff_help.contains("HEAD..WORKTREE"));

    let dg_help = subcommand_help_text("dep-graph").expect("dep-graph help");
    for token in [
        "--direction",
        "--depth",
        "--no-cycles",
        "--external",
        "--cwd",
        "--max-chars",
        "--max-bytes",
        "--timeout",
        "--json-file",
        "--json-stdin",
        "--no-ipc",
        "1..=5",
        "1..=600",
    ] {
        assert!(
            dg_help.contains(token),
            "dep-graph help missing '{token}': {dg_help}"
        );
    }

    let outline_desc = desc_of("quick_outline");
    for token in [
        "Parent.member",
        "Parent::member",
        "compact type fields",
        "view",
        "kinds",
    ] {
        assert!(
            outline_desc.contains(token),
            "quick_outline description missing '{token}': {outline_desc}"
        );
    }
    let outline_help = subcommand_help_text("outline").expect("outline help");
    for token in [
        "Parent.member",
        "Parent::member",
        "compact type fields",
        "--view",
        "--kinds",
    ] {
        assert!(
            outline_help.contains(token),
            "outline help missing '{token}': {outline_help}"
        );
    }

    let checkpoint_schema = registered_schema_by_name("checkpoint");
    let checkpoint_paths_desc = checkpoint_schema["properties"]["paths"]["description"]
        .as_str()
        .expect("checkpoint paths description");
    assert!(
        checkpoint_paths_desc.contains("diff") && checkpoint_paths_desc.contains("rollback"),
        "checkpoint paths description should advertise diff and rollback: {checkpoint_paths_desc}"
    );
    let checkpoint_help = subcommand_help_text("checkpoint").expect("checkpoint help");
    for token in ["diff TARGET [--path FILE]...", "--max-bytes", "--no-ipc"] {
        assert!(
            checkpoint_help.contains(token),
            "checkpoint help missing '{token}': {checkpoint_help}"
        );
    }
    let affected_help = subcommand_help_text("affected-tests").expect("affected-tests help");
    for token in [
        "--cwd",
        "--staged",
        "--history-impact",
        "--max-bytes",
        "--timeout",
        "--no-ipc",
    ] {
        assert!(
            affected_help.contains(token),
            "affected-tests help missing '{token}': {affected_help}"
        );
    }
    let read_help = subcommand_help_text("read").expect("read help");
    for token in [
        "path:42",
        "path::Symbol~N",
        "path::::TopSym",
        "--context",
        "--max-bytes",
        "--no-ipc",
    ] {
        assert!(
            read_help.contains(token),
            "read help missing '{token}': {read_help}"
        );
    }
}

#[test]
fn apply_edits_schema_keys_match_validator_whitelists_exactly() {
    use std::collections::BTreeSet;

    let apply_schema = &full_edit_schema("apply_edits");

    fn collect_props(obj: &Value) -> BTreeSet<&str> {
        obj["properties"]
            .as_object()
            .expect("properties object")
            .keys()
            .map(String::as_str)
            .collect()
    }

    let root_schema_keys = collect_props(apply_schema);
    let root_whitelist: BTreeSet<&str> = agyrs_edits::TOP_LEVEL_KEYS
        .iter()
        .chain(agyrs_edits::RESIDENT_EDIT_KEYS)
        .copied()
        .collect();
    assert_eq!(
        root_schema_keys, root_whitelist,
        "apply_edits top-level properties drifted from the direct and resident validators"
    );
    let pre = &apply_schema["properties"]["preverify"];
    assert_eq!(
        collect_props(pre),
        agyrs_edits::PREVERIFY_KEYS.iter().copied().collect()
    );
    assert_eq!(pre["required"], serde_json::json!(["test", "inputs"]));
    assert_eq!(pre["properties"]["test"]["type"], "string");
    assert_eq!(pre["properties"]["inputs"]["items"]["type"], "string");
    assert_eq!(apply_schema["properties"]["candidate_id"]["type"], "string");

    let edit_schema_keys = collect_props(&apply_schema["properties"]["edits"]["items"]);
    let edit_whitelist: BTreeSet<&str> = agyrs_edits::EDIT_ENTRY_KEYS.iter().copied().collect();
    assert_eq!(
        edit_schema_keys, edit_whitelist,
        "apply_edits edit entry schema properties drifted from EDIT_ENTRY_KEYS"
    );
    assert!(edit_schema_keys.contains("replace_symbol"));
    assert!(edit_schema_keys.contains("insert_symbol"));
    let item = &apply_schema["properties"]["edits"]["items"]["properties"];
    assert_eq!(item["allow_truncation"]["type"], "boolean");
    assert!(!root_schema_keys.contains("allow_truncation"));
    assert!(root_schema_keys.contains("format"));
    assert!(root_schema_keys.contains("session_id"));
    let ast = &apply_schema["properties"]["edits"]["items"]["properties"]["ast"];
    assert_eq!(
        collect_props(ast),
        agyrs_edits::AST_EDIT_KEYS.iter().copied().collect()
    );
    assert_eq!(
        ast["required"],
        serde_json::json!(["pattern", "replacement"])
    );
    assert_eq!(ast["properties"]["language"]["type"], "string");
    assert!(apply_schema.get("required").is_none());
    assert_eq!(
        item["hunks"]["items"]["required"],
        serde_json::json!(["replacement"])
    );
    assert_eq!(
        item["hunks"]["items"]["properties"]["config_path"]["type"],
        "string"
    );

    let hunk_schema_keys = collect_props(
        &apply_schema["properties"]["edits"]["items"]["properties"]["hunks"]["items"],
    );
    let hunk_whitelist: BTreeSet<&str> = agyrs_edits::HUNK_KEYS.iter().copied().collect();
    assert!(!hunk_schema_keys.contains("allow_truncation"));
    assert_eq!(
        hunk_schema_keys, hunk_whitelist,
        "apply_edits hunk schema properties drifted from HUNK_KEYS"
    );
}

#[tokio::test]
async fn batch_search_and_checkpoint_schema_keys_match_validator_whitelists_and_null_parity() {
    use serde_json::json;
    use std::collections::BTreeSet;

    fn collect_props(obj: &Value) -> BTreeSet<&str> {
        obj["properties"]
            .as_object()
            .expect("properties object")
            .keys()
            .map(String::as_str)
            .collect()
    }

    let search_schema = registered_schema_by_name("batch_search");
    let search_types =
        search_schema["properties"]["queries"]["items"]["properties"]["type"]["enum"]
            .as_array()
            .expect("batch_search type enum");
    assert!(
        search_types.iter().any(|v| v.as_str() == Some("fuzzy")),
        "batch_search queries[].type enum must include 'fuzzy'"
    );
    assert!(search_types.iter().any(|value| value == "symbol"));
    let modes =
        &search_schema["properties"]["queries"]["items"]["properties"]["output_mode"]["enum"];
    assert!(
        modes
            .as_array()
            .unwrap()
            .iter()
            .any(|mode| mode == "totals")
    );
    let slices_schema = registered_schema_by_name("read_slices");
    assert!(
        slices_schema["properties"]
            .get("skeleton_fallback")
            .is_some(),
        "read_slices schema must expose 'skeleton_fallback'"
    );
    let search_top_whitelist: BTreeSet<&str> = TOP_LEVEL_KEYS.iter().copied().collect();
    assert_eq!(
        collect_props(&search_schema),
        search_top_whitelist,
        "batch_search top-level schema properties drifted from TOP_LEVEL_KEYS"
    );
    let query_whitelist: BTreeSet<&str> = QUERY_KEYS.iter().copied().collect();
    assert_eq!(
        collect_props(&search_schema["properties"]["queries"]["items"]),
        query_whitelist,
        "batch_search query schema properties drifted from QUERY_KEYS"
    );

    let checkpoint_schema = registered_schema_by_name("checkpoint");
    let checkpoint_whitelist: BTreeSet<&str> = CHECKPOINT_KEYS.iter().copied().collect();
    assert_eq!(
        collect_props(&checkpoint_schema),
        checkpoint_whitelist,
        "checkpoint schema properties drifted from CHECKPOINT_KEYS"
    );
    assert!(checkpoint_schema["properties"].get("session_id").is_some());
    assert_eq!(
        collect_props(&registered_schema_by_name("changes")),
        crate::changes::CHANGES_KEYS.iter().copied().collect()
    );
    assert!(search_types.contains(&json!("ast")));

    let apply_ok = agyrs_edits::parse_apply_edits_from_json(
        &json!({
            "edits": [{ "path": "a.txt", "create": "ok" }],
            "dry_run": null,
            "best_effort": null,
            "show_diff": null,
            "rollback_on_verify_fail": null,
            "strict_rev": null
        }),
        9_800,
    )
    .expect("null optional bools in apply_edits must default cleanly");
    assert!(!apply_ok.rollback_on_verify_fail);
    assert!(
        agyrs_edits::parse_apply_edits_from_json(
            &json!({
                "edits": [{ "path": "a.txt", "create": "ok" }],
                "rollback_on_verify_fail": "true"
            }),
            9_800,
        )
        .is_err(),
        "string boolean for rollback_on_verify_fail must be rejected consistently"
    );

    let tmp = std::env::temp_dir().join(format!("agyrs-contract-null-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("mkdir");
    std::fs::write(tmp.join("sample.rs"), "fn needle() {}\n").expect("write sample");

    let search_null = json!({
        "type": "text",
        "pattern": "needle",
        "multiline": null,
        "case_sensitive": null,
        "include_ignored": null,
        "with_stats": null,
        "word_boundary": null,
        "enclosing": null,
        "definition_body": null,
        "exclude_tests": null,
        "exclude_comments": null,
        "exclude_strings": null
    });
    let analyzer: std::sync::Arc<dyn agyrs_core::AstAnalyzer> =
        std::sync::Arc::new(agyrs_outline::TreeSitterAstAnalyzer);
    let search_null_out = agyrs_search::run_batch_search(
        json!({ "queries": [search_null] }),
        &tmp,
        agyrs_core::ToolRuntimeConfig::default(),
        std::sync::Arc::clone(&analyzer),
    )
    .await;
    assert!(
        !search_null_out.is_error && search_null_out.text.contains("sample.rs"),
        "null optional bools in batch_search query must default cleanly: {}",
        search_null_out.text
    );

    let search_str_bool = json!({
        "type": "text",
        "pattern": "needle",
        "case_sensitive": "true"
    });
    let search_bad_out = agyrs_search::run_batch_search(
        json!({ "queries": [search_str_bool] }),
        &tmp,
        agyrs_core::ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        search_bad_out
            .text
            .contains("case_sensitive must be a boolean"),
        "string boolean for case_sensitive must be rejected: {}",
        search_bad_out.text
    );
    let _ = std::fs::remove_dir_all(&tmp);

    let ckpt_out = agyrs_edits::run_checkpoint(
        json!({ "action": "list", "dry_run": null, "force": null }),
        std::path::Path::new("."),
        agyrs_core::ToolRuntimeConfig::default(),
    )
    .await;
    assert!(ckpt_out.is_error);
    assert!(
        ckpt_out.text.contains("resident MCP session"),
        "null dry_run/force must pass serde validation before IPC check, got: {}",
        ckpt_out.text
    );
}

#[test]
fn mcp_tool_schemas_forbid_one_of_any_of_and_ref() {
    let tools = register_default_tools(None, None);
    assert_eq!(tools.len(), TOOL_SPECS.len());
    for tool in &tools {
        assert!(
            tool.definition["title"]
                .as_str()
                .is_some_and(|t| !t.trim().is_empty()),
            "MCP tool '{}' must expose a non-empty title",
            tool.name
        );
        assert_schema_forbids_composite_keywords(
            &tool.name,
            "inputSchema",
            &tool.definition["inputSchema"],
        );
    }
}

#[test]
fn plugin_bundle_templates_version_and_rule_budgets_stay_aligned() {
    use std::path::Path;

    const ANTIGRAVITY_RULE_CAP_BYTES: usize = 24_000;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("workspace root");

    let read_utf8_no_bom = |rel: &str| -> (String, usize) {
        let path = repo_root.join(rel);
        let raw = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        assert!(
            !raw.starts_with(&[0xEF, 0xBB, 0xBF]),
            "{rel} must be UTF-8 without BOM"
        );
        let len = raw.len();
        let text =
            String::from_utf8(raw).unwrap_or_else(|e| panic!("{rel} must be valid UTF-8: {e}"));
        (text, len)
    };

    // 1. plugin/plugin.json matches Cargo workspace version, brand name & logo asset exists.
    let (manifest_raw, _) = read_utf8_no_bom("plugin/plugin.json");
    let manifest: Value =
        serde_json::from_str(&manifest_raw).expect("plugin/plugin.json valid JSON");
    assert_eq!(
        manifest["name"].as_str(),
        Some("agyrs"),
        "plugin/plugin.json name must be 'agyrs'"
    );
    assert_eq!(
        manifest["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION")),
        "plugin/plugin.json version drifted from Cargo.toml workspace version"
    );
    let logo_rel = manifest["logo"]
        .as_str()
        .expect("plugin/plugin.json logo string");
    assert!(
        repo_root.join("plugin").join(logo_rel).is_file(),
        "plugin logo asset missing: plugin/{logo_rel}"
    );

    // 2. The installer renders eager tools from the manifest. Keep the template host-specific.
    let (win_mcp_tpl_raw, _) = read_utf8_no_bom("plugin/mcp_config.template.json");
    let win_mcp_tpl: Value =
        serde_json::from_str(&win_mcp_tpl_raw).expect("plugin/mcp_config.template.json valid JSON");
    let win_srv = &win_mcp_tpl["mcpServers"]["agyrs"];
    assert_eq!(win_srv["command"].as_str(), Some("__AGYRS_BIN__"));
    let win_args = win_srv["args"]
        .as_array()
        .expect("mcp_config.template.json args array");
    assert!(
        !win_args
            .iter()
            .filter_map(Value::as_str)
            .any(|v| matches!(v.split('=').next(), Some("--tools" | "--eager-tools"))),
        "plugin/mcp_config.template.json should rely on binary defaults instead of pinning static --tools/--eager-tools lists"
    );
    assert!(
        win_args.iter().any(|v| v.as_str() == Some("--ipc")),
        "plugin/mcp_config.template.json must enable --ipc by default"
    );
    let win_env = win_srv["env"]
        .as_object()
        .expect("mcp_config.template.json env object");
    let expected_max_inline = agyrs_core::limits::ANTIGRAVITY_INLINE_MAX_BYTES.to_string();
    for (key, expected) in [
        ("AGYRS_MAX_INLINE_BYTES", expected_max_inline.as_str()),
        ("AGYRS_SHELL_COMPACT_DEFAULT", "1"),
        ("AGYRS_SHELL_STRUCTURED_CONTENT", "0"),
        ("AGYRS_SHELL_REQUIRE_CWD", "0"),
        (
            "AGYRS_SHELL_DEFAULT_PREVIEW_BYTES",
            expected_max_inline.as_str(),
        ),
        ("AGYRS_SHELL_SCRUB_ENV", "0"),
    ] {
        assert_eq!(
            win_env.get(key).and_then(Value::as_str),
            Some(expected),
            "plugin/mcp_config.template.json env.{key} drifted"
        );
    }

    assert!(
        win_srv.get("tools").is_none(),
        "the Antigravity template must not duplicate the compiled eager tool list"
    );

    let max_inline_env = win_srv["env"]["AGYRS_MAX_INLINE_BYTES"]
        .as_str()
        .expect("AGYRS_MAX_INLINE_BYTES env string")
        .parse::<usize>()
        .expect("AGYRS_MAX_INLINE_BYTES numeric");
    assert_eq!(
        max_inline_env,
        agyrs_core::limits::ANTIGRAVITY_INLINE_MAX_BYTES
    );

    // 3. plugin/hooks.template.json stays valid and targets all 4 lifecycle hooks.
    let (hooks_tpl_raw, _) = read_utf8_no_bom("plugin/hooks.template.json");
    let hooks_tpl: Value =
        serde_json::from_str(&hooks_tpl_raw).expect("plugin/hooks.template.json valid JSON");
    let hook = &hooks_tpl["agyrs-snapshot"]["SessionStart"][0];
    assert_eq!(hook["type"].as_str(), Some("command"));
    assert_eq!(
        hook["command"].as_str(),
        Some("__AGYRS_BIN_CMD__ session-start")
    );
    assert!(
        hook["timeout"].as_u64().is_some_and(|t| t >= 1),
        "plugin/hooks.template.json SessionStart timeout must be >= 1"
    );
    assert_eq!(
        hooks_tpl["agyrs-guard"]["PreToolUse"][0]["hooks"][0]["command"].as_str(),
        Some("__AGYRS_BIN_CMD__ hook-pre-tool")
    );
    assert_eq!(
        hooks_tpl["agyrs-invalidate"]["PostToolUse"][0]["hooks"][0]["command"].as_str(),
        Some("__AGYRS_BIN_CMD__ hook-post-tool")
    );
    assert_eq!(
        hooks_tpl["agyrs-notice"]["PreInvocation"][0]["command"].as_str(),
        Some("__AGYRS_BIN_CMD__ hook-pre-invocation")
    );

    // 4. Root AGENTS.md, plugin/rules/AGENTS.{windows,windows-code}.md, and all skills/*/SKILL.md stay under 24,000 B.
    for rel in [
        "AGENTS.md",
        "plugin/rules/AGENTS.windows.md",
        "plugin/rules/AGENTS.windows-code.md",
    ] {
        let (_, bytes) = read_utf8_no_bom(rel);
        assert!(
            bytes < ANTIGRAVITY_RULE_CAP_BYTES,
            "{rel} is {bytes} B, exceeding Antigravity's {ANTIGRAVITY_RULE_CAP_BYTES} B cap"
        );
    }

    let (win_rule, _) = read_utf8_no_bom("plugin/rules/AGENTS.windows.md");
    for removed in [
        "agyrs_code",
        "agyrs_shell",
        "compact_mode",
        "request_status",
        "request_id",
        "agy-fast",
        "gitbash-mcp",
        "wsl-doctor",
        "wsl_doctor",
        "WSL 2",
    ] {
        assert!(
            !win_rule.contains(removed),
            "plugin/rules/AGENTS.windows.md must not reference removed/legacy token '{removed}'"
        );
    }

    let (win_code_rule, _) = read_utf8_no_bom("plugin/rules/AGENTS.windows-code.md");
    for forbidden in [
        "apply_edits(verify)",
        "agyrs_code",
        "agyrs_shell",
        "compact_mode",
        "request_status",
        "request_id",
        "agy-fast",
        "gitbash-mcp",
        "wsl-doctor",
        "wsl_doctor",
        "WSL 2",
    ] {
        assert!(
            !win_code_rule.contains(forbidden),
            "plugin/rules/AGENTS.windows-code.md must not reference forbidden/legacy token '{forbidden}'"
        );
    }

    let skills_dir = repo_root.join("skills");
    let mut skill_names = BTreeSet::new();
    for entry in std::fs::read_dir(&skills_dir).expect("read skills/") {
        let entry = entry.expect("skill dir entry");
        if entry.file_type().expect("file_type").is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("skills/{name}/SKILL.md");
            let (_, bytes) = read_utf8_no_bom(&rel);
            assert!(
                bytes < ANTIGRAVITY_RULE_CAP_BYTES,
                "{rel} is {bytes} B, exceeding Antigravity's {ANTIGRAVITY_RULE_CAP_BYTES} B cap"
            );
            skill_names.insert(name);
        }
    }
    let expected_skills: BTreeSet<String> = ["agyrs-code-intel", "agyrs-edit-shell"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(
        skill_names, expected_skills,
        "expected exact Wave 1D skill directories (found: {skill_names:?})"
    );
}

#[test]
fn cli_help_numeric_bounds_match_domain_ssot() {
    use agyrs_analyze::{
        DEFAULT_CALLERS_PER_SYMBOL, DEFAULT_DEP_GRAPH_DEPTH, DEFAULT_PACK_FILES,
        DEFAULT_REFS_RESULTS, MAX_CALLERS_PER_SYMBOL, MAX_DEP_GRAPH_DEPTH, MAX_PACK_FILES,
        MAX_REFS_RESULTS, MIN_CALLERS_PER_SYMBOL, MIN_DEP_GRAPH_DEPTH, MIN_PACK_FILES,
        MIN_REFS_RESULTS,
    };
    use agyrs_core::limits::{
        DEFAULT_OUTLINE_MIN_MAX_CHARS, DEFAULT_SEARCH_MIN_MAX_CHARS,
        DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS, DEFAULT_VERIFY_MAX_CHARS, DEFAULT_VERIFY_TIMEOUT_MS,
        DEFAULT_VERIFY_TIMEOUT_SEC, MAX_INLINE_MAX_BYTES, MAX_SNAPSHOT_BYTES, MCP_CALL_BUDGET_SEC,
        MIN_INLINE_MAX_BYTES, MIN_VERIFY_MAX_CHARS,
    };
    use agyrs_outline::{MAX_DIR_OUTLINE_FILES, MAX_SLICE_CONTEXT_LINES};
    use agyrs_search::{DEFAULT_FUZZY_MAX_RESULTS, DEFAULT_MAX_RESULTS};
    use agyrs_verify::VERIFY_MAX_CAPTURE_BYTES;

    fn find_help_line<'a>(help: &'a str, subcmd: &str, needle: &str) -> &'a str {
        help.lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| {
                panic!("help for '{subcmd}' missing line containing '{needle}':\n{help}")
            })
    }

    fn parse_leading_uint(s: &str, ctx: &str) -> u64 {
        let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        assert!(
            !digits.is_empty(),
            "expected leading integer in {ctx}, got: {s:?}"
        );
        digits
            .parse::<u64>()
            .unwrap_or_else(|e| panic!("invalid integer in {ctx} ({digits:?}): {e}"))
    }

    fn parse_range_bounds_on_line(line: &str, ctx: &str) -> (u64, u64) {
        let idx = line
            .find("..=")
            .unwrap_or_else(|| panic!("expected '..=' range in {ctx}, line={line:?}"));
        let left_rev: String = line[..idx]
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let left: String = left_rev.chars().rev().collect();
        assert!(
            !left.is_empty(),
            "expected lower bound before '..=' in {ctx}, line={line:?}"
        );
        let min = left.parse::<u64>().expect("valid min u64");
        let max = parse_leading_uint(&line[idx + 3..], ctx);
        (min, max)
    }

    fn parse_default_uint_on_line(line: &str, ctx: &str) -> u64 {
        let idx = line
            .find("default:")
            .unwrap_or_else(|| panic!("expected 'default:' in {ctx}, line={line:?}"));
        let rest = line[idx + "default:".len()..].trim_start();
        parse_leading_uint(rest, ctx)
    }

    fn parse_uint_after(text: &str, prefix: &str, ctx: &str) -> u64 {
        let idx = text
            .find(prefix)
            .unwrap_or_else(|| panic!("expected '{prefix}' in {ctx}, text={text:?}"));
        let rest = text[idx + prefix.len()..].trim_start();
        parse_leading_uint(rest, ctx)
    }

    let assert_max_bytes_bounds = |help: &str, subcmd: &str| {
        let line = find_help_line(help, subcmd, "--max-bytes <N>");
        assert_eq!(
            parse_range_bounds_on_line(line, &format!("{subcmd} --max-bytes")),
            (
                MIN_INLINE_MAX_BYTES as u64,
                crate::cli::CLI_MAX_BYTES_CEILING as u64
            ),
            "{subcmd} --max-bytes bounds drifted"
        );
        assert_eq!(
            parse_default_uint_on_line(line, &format!("{subcmd} --max-bytes")),
            DEFAULT_INLINE_MAX_BYTES as u64,
            "{subcmd} --max-bytes default drifted"
        );
    };

    let assert_timeout_bounds = |help: &str, subcmd: &str| {
        let line = find_help_line(help, subcmd, "--timeout <SEC>");
        assert_eq!(
            parse_range_bounds_on_line(line, &format!("{subcmd} --timeout")),
            (1, 600),
            "{subcmd} --timeout bounds drifted"
        );
        assert_eq!(
            parse_default_uint_on_line(line, &format!("{subcmd} --timeout")),
            MCP_CALL_BUDGET_SEC,
            "{subcmd} --timeout default drifted"
        );
    };

    // snapshot
    let snapshot = subcommand_help_text("snapshot").expect("snapshot help");
    let snap_bytes = find_help_line(snapshot, "snapshot", "--max-bytes <N>");
    assert_eq!(
        parse_range_bounds_on_line(snap_bytes, "snapshot --max-bytes"),
        (128, MAX_INLINE_MAX_BYTES as u64)
    );
    assert_eq!(
        parse_default_uint_on_line(snap_bytes, "snapshot --max-bytes"),
        MAX_SNAPSHOT_BYTES as u64
    );
    let snap_git = find_help_line(snapshot, "snapshot", "--git-timeout-ms <MS>");
    assert_eq!(
        parse_range_bounds_on_line(snap_git, "snapshot --git-timeout-ms"),
        (50, 30_000)
    );
    assert_eq!(
        parse_default_uint_on_line(snap_git, "snapshot --git-timeout-ms"),
        DEFAULT_SNAPSHOT_GIT_TIMEOUT_MS
    );

    // outline
    let outline = subcommand_help_text("outline").expect("outline help");
    let outline_head = find_help_line(outline, "outline", "dirs auto-expand up to ");
    assert_eq!(
        parse_range_bounds_on_line(outline_head, "outline paths"),
        (1, MAX_OUTLINES as u64)
    );
    assert_eq!(
        parse_uint_after(outline_head, "dirs auto-expand up to ", "outline dirs"),
        MAX_DIR_OUTLINE_FILES as u64
    );
    assert_max_bytes_bounds(outline, "outline");

    // checkpoint
    let checkpoint = subcommand_help_text("checkpoint").expect("checkpoint help");
    assert_max_bytes_bounds(checkpoint, "checkpoint");

    // affected-tests
    let affected = subcommand_help_text("affected-tests").expect("affected-tests help");
    assert_max_bytes_bounds(affected, "affected-tests");
    assert_timeout_bounds(affected, "affected-tests");

    // read
    let read = subcommand_help_text("read").expect("read help");
    let read_radius = find_help_line(read, "read", "default radius ");
    assert_eq!(
        parse_uint_after(read_radius, "default radius ", "read radius"),
        8
    );
    let read_ctx = find_help_line(read, "read", "-C, --context <N>");
    assert_eq!(
        parse_range_bounds_on_line(read_ctx, "read --context"),
        (0, MAX_SLICE_CONTEXT_LINES as u64)
    );
    assert_max_bytes_bounds(read, "read");
    assert_timeout_bounds(read, "read");

    // search
    let search = subcommand_help_text("search").expect("search help");
    let search_queries = find_help_line(search, "search", "parallel queries via JSON");
    assert_eq!(
        parse_range_bounds_on_line(search_queries, "search queries"),
        (1, MAX_QUERIES_PER_CALL as u64)
    );
    let search_depth = find_help_line(search, "search", "--max-depth <N>");
    assert_eq!(
        parse_range_bounds_on_line(search_depth, "search --max-depth"),
        (MIN_MAX_DEPTH as u64, MAX_MAX_DEPTH as u64)
    );
    let search_ctx = find_help_line(search, "search", "-C, --context <N>");
    assert_eq!(
        parse_range_bounds_on_line(search_ctx, "search --context"),
        (0, MAX_CONTEXT_LINES as u64)
    );
    let search_res = find_help_line(search, "search", "--max-results <N>");
    assert_eq!(
        parse_range_bounds_on_line(search_res, "search --max-results"),
        (MIN_MAX_RESULTS as u64, MAX_MAX_RESULTS as u64)
    );
    assert_eq!(
        parse_default_uint_on_line(search_res, "search --max-results"),
        DEFAULT_MAX_RESULTS as u64
    );
    let search_line_chars = find_help_line(search, "search", "--max-line-chars <N>");
    assert_eq!(
        parse_range_bounds_on_line(search_line_chars, "search --max-line-chars"),
        (MIN_MAX_LINE_CHARS as u64, MAX_MAX_LINE_CHARS as u64)
    );
    assert_max_bytes_bounds(search, "search");
    assert_timeout_bounds(search, "search");
    assert!(search.contains(&format!("-t fuzzy defaults to {DEFAULT_MAX_RESULTS}")));
    assert!(search.contains(&format!(
        "fuzzy queries default to {DEFAULT_FUZZY_MAX_RESULTS}"
    )));
    for (command, help, minimum) in [
        ("outline", outline, DEFAULT_OUTLINE_MIN_MAX_CHARS),
        ("search", search, DEFAULT_SEARCH_MIN_MAX_CHARS),
    ] {
        let line = find_help_line(help, command, "--max-chars <N>");
        assert_eq!(
            parse_uint_after(line, "round up to ", command),
            minimum as u64
        );
        assert_eq!(line.contains("--fuzzy"), command == "search");
    }

    // apply
    let apply = subcommand_help_text("apply").expect("apply help");
    let apply_edits = find_help_line(apply, "apply", "file edits in a two-phase");
    assert_eq!(
        parse_range_bounds_on_line(apply_edits, "apply edits"),
        (1, MAX_EDITS_PER_CALL as u64)
    );
    let apply_verify_ms = find_help_line(apply, "apply", "--verify-timeout-ms <MS>");
    assert_eq!(
        parse_range_bounds_on_line(apply_verify_ms, "apply --verify-timeout-ms"),
        (MIN_VERIFY_TIMEOUT_MS, MAX_VERIFY_TIMEOUT_MS)
    );
    assert_eq!(
        parse_default_uint_on_line(apply_verify_ms, "apply --verify-timeout-ms"),
        DEFAULT_VERIFY_TIMEOUT_MS
    );
    assert_max_bytes_bounds(apply, "apply");

    // verify
    let verify = subcommand_help_text("verify").expect("verify help");
    let verify_cap = find_help_line(verify, "verify", "captures up to ");
    assert!(verify_cap.contains("per stream"));
    assert_eq!(
        parse_uint_after(verify_cap, "captures up to ", "verify capture"),
        (VERIFY_MAX_CAPTURE_BYTES / (1024 * 1024)) as u64
    );
    let verify_t = find_help_line(verify, "verify", "-t, --timeout <SEC>");
    assert_eq!(
        parse_range_bounds_on_line(verify_t, "verify --timeout"),
        (1, 3_600)
    );
    assert_eq!(
        parse_default_uint_on_line(verify_t, "verify --timeout"),
        DEFAULT_VERIFY_TIMEOUT_SEC
    );
    let verify_chars = find_help_line(verify, "verify", "--max-chars <N>");
    assert_eq!(
        parse_range_bounds_on_line(verify_chars, "verify --max-chars"),
        (
            MIN_VERIFY_MAX_CHARS as u64,
            crate::cli::CLI_MAX_BYTES_CEILING as u64
        )
    );
    assert_eq!(
        parse_default_uint_on_line(verify_chars, "verify --max-chars"),
        DEFAULT_VERIFY_MAX_CHARS as u64
    );
    let verify_bytes = find_help_line(verify, "verify", "--max-bytes <N>");
    assert_eq!(
        parse_range_bounds_on_line(verify_bytes, "verify --max-bytes"),
        (256, crate::cli::CLI_MAX_BYTES_CEILING as u64)
    );
    assert_eq!(
        parse_default_uint_on_line(verify_bytes, "verify --max-bytes"),
        DEFAULT_INLINE_MAX_BYTES as u64
    );

    // diff-impact
    let diff = subcommand_help_text("diff-impact").expect("diff-impact help");
    let diff_callers = find_help_line(diff, "diff-impact", "--max-callers <N>");
    assert_eq!(
        parse_range_bounds_on_line(diff_callers, "diff-impact --max-callers"),
        (MIN_CALLERS_PER_SYMBOL as u64, MAX_CALLERS_PER_SYMBOL as u64)
    );
    assert_eq!(
        parse_default_uint_on_line(diff_callers, "diff-impact --max-callers"),
        DEFAULT_CALLERS_PER_SYMBOL as u64
    );
    assert_max_bytes_bounds(diff, "diff-impact");
    assert_timeout_bounds(diff, "diff-impact");

    // dep-graph
    let dg = subcommand_help_text("dep-graph").expect("dep-graph help");
    let dg_depth = find_help_line(dg, "dep-graph", "--depth <N>");
    assert_eq!(
        parse_range_bounds_on_line(dg_depth, "dep-graph --depth"),
        (MIN_DEP_GRAPH_DEPTH as u64, MAX_DEP_GRAPH_DEPTH as u64)
    );
    assert_eq!(
        parse_default_uint_on_line(dg_depth, "dep-graph --depth"),
        DEFAULT_DEP_GRAPH_DEPTH as u64
    );
    assert_max_bytes_bounds(dg, "dep-graph");
    assert_timeout_bounds(dg, "dep-graph");

    // refs
    let refs = subcommand_help_text("refs").expect("refs help");
    let refs_res = find_help_line(refs, "refs", "--max-results <N>");
    assert_eq!(
        parse_range_bounds_on_line(refs_res, "refs --max-results"),
        (MIN_REFS_RESULTS as u64, MAX_REFS_RESULTS as u64)
    );
    assert_eq!(
        parse_default_uint_on_line(refs_res, "refs --max-results"),
        DEFAULT_REFS_RESULTS as u64
    );
    assert_max_bytes_bounds(refs, "refs");
    assert_timeout_bounds(refs, "refs");

    // pack
    let pack = subcommand_help_text("pack").expect("pack help");
    let pack_deps = find_help_line(pack, "pack", "--from-deps[=<N>]");
    assert_eq!(
        parse_range_bounds_on_line(pack_deps, "pack --from-deps"),
        (MIN_DEP_GRAPH_DEPTH as u64, MAX_DEP_GRAPH_DEPTH as u64)
    );
    assert_eq!(
        parse_default_uint_on_line(pack_deps, "pack --from-deps"),
        DEFAULT_DEP_GRAPH_DEPTH as u64
    );
    let pack_files = find_help_line(pack, "pack", "--max-files <N>");
    assert_eq!(
        parse_range_bounds_on_line(pack_files, "pack --max-files"),
        (MIN_PACK_FILES as u64, MAX_PACK_FILES as u64)
    );
    assert_eq!(
        parse_default_uint_on_line(pack_files, "pack --max-files"),
        DEFAULT_PACK_FILES as u64
    );
    let pack_out = find_help_line(pack, "pack", "-o, --out <FILE>");
    assert_eq!(
        parse_uint_after(pack_out, "default budget to ", "pack --out"),
        (crate::cli::DEFAULT_PACK_OUT_BYTES / 1024) as u64
    );
    assert_max_bytes_bounds(pack, "pack");
    assert_timeout_bounds(pack, "pack");

    // analyze
    let analyze = subcommand_help_text("analyze").expect("analyze help");
    let analyze_callers = find_help_line(analyze, "analyze", "--max-callers <N>");
    assert_eq!(
        parse_range_bounds_on_line(analyze_callers, "analyze --max-callers"),
        (MIN_CALLERS_PER_SYMBOL as u64, MAX_CALLERS_PER_SYMBOL as u64)
    );
    let analyze_depth = find_help_line(analyze, "analyze", "--depth <N>");
    assert_eq!(
        parse_range_bounds_on_line(analyze_depth, "analyze --depth"),
        (MIN_DEP_GRAPH_DEPTH as u64, MAX_DEP_GRAPH_DEPTH as u64)
    );
    let analyze_results = find_help_line(analyze, "analyze", "--max-results <N>");
    use crate::lsp_tools::{
        DEFAULT_LSP_RESULTS, MAX_LSP_CHARS, MAX_RESULTS_CEILING, MIN_LSP_CHARS,
    };
    assert!(analyze_results.contains(&format!(
        "symbol_refs: {DEFAULT_REFS_RESULTS}, semantic_refs/diagnostics: {DEFAULT_LSP_RESULTS}"
    )));
    for command in ["diagnostics", "semantic-refs"] {
        let help = subcommand_help_text(command).unwrap();
        let results = find_help_line(help, command, "--max-results <N>");
        assert_eq!(
            parse_range_bounds_on_line(results, command),
            (1, MAX_RESULTS_CEILING as u64)
        );
        assert_eq!(
            parse_default_uint_on_line(results, command),
            DEFAULT_LSP_RESULTS as u64
        );
        let chars = find_help_line(help, command, "--max-chars <N>");
        assert!(chars.contains("within max-bytes"), "{command}: {chars}");
        assert_eq!(
            parse_range_bounds_on_line(chars, command),
            (MIN_LSP_CHARS as u64, MAX_LSP_CHARS as u64)
        );
    }
    let rename = subcommand_help_text("rename-symbol").unwrap();
    assert_max_bytes_bounds(rename, "rename-symbol");
    assert_timeout_bounds(rename, "rename-symbol");
    assert!(find_help_line(rename, "rename-symbol", "--syntax-check").contains("warn (default)"));
    let lsp = subcommand_help_text("lsp").unwrap();
    assert!(find_help_line(lsp, "lsp", "--action").contains("status (default)"));
    assert_eq!(
        parse_range_bounds_on_line(analyze_results, "analyze --max-results"),
        (MIN_REFS_RESULTS as u64, MAX_REFS_RESULTS as u64)
    );
    let analyze_files = find_help_line(analyze, "analyze", "--max-files <N>");
    assert_eq!(
        parse_range_bounds_on_line(analyze_files, "analyze --max-files"),
        (MIN_PACK_FILES as u64, MAX_PACK_FILES as u64)
    );
    assert_max_bytes_bounds(analyze, "analyze");
    assert_timeout_bounds(analyze, "analyze");
}

#[tokio::test]
async fn cli_exit_help_distinguishes_tool_validation_from_parse_errors() {
    let help = root_help_text();
    let args = ["--no-ipc", "--json-stdin"].map(str::to_owned);
    for (input, code, reason) in [
        ("{}", 1, "arguments rejected by the tool"),
        ("{", 2, "malformed JSON"),
    ] {
        let out = crate::cli::run_cli_subcommand("search", &args, Some(input)).await;
        assert_eq!(out.exit_code, code, "{out:?}");
        assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{out:?}");
        let prefix = format!("{code}  ");
        assert!(
            help.lines()
                .any(|line| line.starts_with(&prefix) && line.contains(reason))
        );
    }
    // Both inputs are numeric. The depth bound is checked by the tool, the
    // result count bound by the CLI parser before dispatch.
    for (flag, code) in [("--max-depth", 1), ("--max-results", 2)] {
        let args = ["--no-ipc", "example", flag, "0"].map(str::to_owned);
        let out = crate::cli::run_cli_subcommand("trace", &args, None).await;
        assert_eq!(out.exit_code, code, "{flag}: {out:?}");
        assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{out:?}");
    }
}

#[test]
fn cli_help_and_schema_wording_match_actual_behavior() {
    let root = root_help_text();
    for usage in [
        "analyze <ACTION>",
        "search [OPTIONS] <PATTERN>",
        "outline [OPTIONS] <PATHS...>",
        "code-actions --path FILE (--line N | --symbol NAME)",
        "semantic-refs <FILE> (SYMBOL | --line N)",
        "semantic-refs --symbol NAME [--scope PATH]",
        "JSON on stdout",
        "child exit code",
        "124 on timeout",
    ] {
        assert!(root.contains(usage), "root help missing {usage}");
    }

    let rename_usage = "rename-symbol [OPTIONS] <PATH> <NEW_NAME> (--line N | --symbol NAME)";
    assert!(root.contains(rename_usage));
    let rename = subcommand_help_text("rename-symbol").unwrap();
    assert!(rename.contains(rename_usage));
    let read = subcommand_help_text("read").unwrap();
    assert!(read.lines().any(
        |line| line.contains("--skeleton-fallback") && line.contains("only for symbol slices")
    ));

    let checkpoint = subcommand_help_text("checkpoint").unwrap();
    assert!(checkpoint.contains("`last` selects the latest transaction"));
    assert!(checkpoint.contains("`initial` selects all transactions"));

    let refs = subcommand_help_text("semantic-refs").unwrap();
    assert!(refs.contains("Use --scope to limit results"));
    assert!(refs.lines().any(|line| line.contains("--exclude-tests")
        && line.contains("LSP")
        && line.contains("AST")));

    let lsp = subcommand_help_text("lsp").unwrap();
    assert!(lsp.contains("'agyrs lsp stop' stops all servers"));
    assert!(lsp.contains("directory requires --language"));
    assert!(lsp.contains("agyrs lsp stop --path . --language rust"));

    let search_help = subcommand_help_text("search").expect("search help");
    assert!(search_help.contains("Git has no default line limit"));
    assert!(search_help.contains("line-oriented output"));
    assert!(search_help.contains("Patch output ignores this option"));
    assert!(
        !search_help.contains("\n\\"),
        "search help must not contain stray escaped backslashes"
    );
    assert!(
        !search_help.contains("CLI only"),
        "search --fuzzy help must reflect MCP support"
    );

    let search = registered_schema_by_name("batch_search");
    let query = &search["properties"]["queries"]["items"]["properties"];
    let limits = query["max_results"]["description"].as_str().unwrap();
    assert!(limits.contains("Git line limit is opt-in") && limits.contains("Patches ignore"));
    let enclosing = query["enclosing"]["description"].as_str().unwrap();
    assert!(enclosing.contains("totals omit") && enclosing.contains("enclosing_role=def/ref"));

    let apply_help = subcommand_help_text("apply").expect("apply help");
    assert!(!apply_help.contains("< patch.json"));
    assert!(apply_help.contains("agyrs apply --json-file patch.json --dry-run"));
    for (help, supports_record) in [(apply_help, true), (rename, false)] {
        let note = help
            .lines()
            .find(|line| line.contains("resident job_wait"))
            .unwrap();
        assert!(note.contains("--rollback-on-verify-fail"));
        assert_eq!(note.contains("--verify-record"), supports_record);
    }
    assert!(
        !apply_help.contains("after commit"),
        "apply --format runs before commit"
    );

    assert!(apply_help.contains("Language defaults to the file type"));
    assert!(apply_help.contains("--format is supported with execution permission"));
    assert!(apply_help.contains("AST rewrites reject --best-effort"));

    let apply_schema = registered_schema_by_name("apply_edits");
    let format_desc = apply_schema["properties"]["format"]["description"]
        .as_str()
        .expect("apply_edits.format description");
    assert!(
        !format_desc.contains("after commit") && format_desc.contains("before commit"),
        "unexpected apply_edits.format description: {format_desc}"
    );
}
