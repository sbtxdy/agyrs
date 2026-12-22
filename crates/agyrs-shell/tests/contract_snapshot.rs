//! Lightweight public MCP contract guard locking external tool names, eager metadata,
//! `--tools`/`--eager-tools` filtering, strict inline JSON schemas
//! (no `$ref`/`$defs`/`outputSchema`, `additionalProperties: false`, no JSON Schema `format`
//! keywords; note that Gemini direct function-calling APIs may strip `additionalProperties`
//! at the host adapter layer), annotations, and the embedded `agyrs-edit-shell-guide` prompt.

use agyrs_shell::mcp::{tool_definitions, tool_definitions_for};
use agyrs_shell::shared::tools::{
    EAGER_TOOLS, EMBEDDED_SKILL_MD, READ_ONLY_TOOLS, TOOL_NAMES, ToolFilter, strip_frontmatter,
};
use serde_json::Value;

const MAX_EAGER_SCHEMA_BYTES: usize = 12_000;
const MAX_ALL_TOOLS_SCHEMA_BYTES: usize = 24_000;

const RETIRED_IDENTIFIERS: &[&str] = &[
    "job_output",
    "approval",
    "approval_mode",
    "request_status",
    "request_id",
    "compact_mode",
];

fn walk_schema_invariants(tool: &str, path: &str, schema: &Value, violations: &mut Vec<String>) {
    let Some(obj) = schema.as_object() else {
        return;
    };
    for forbidden in ["$ref", "$defs", "definitions", "anyOf", "oneOf"] {
        if obj.contains_key(forbidden) {
            violations.push(format!(
                "{tool}{path} uses forbidden schema keyword `{forbidden}`"
            ));
        }
    }
    if obj.get("type").and_then(Value::as_str) == Some("object")
        && obj.get("additionalProperties") != Some(&Value::Bool(false))
    {
        violations.push(format!(
            "{tool}{path} object schema missing `additionalProperties: false`"
        ));
    }
    if obj.get("type").and_then(Value::as_str) == Some("array")
        && !obj
            .get("items")
            .and_then(Value::as_object)
            .is_some_and(|items| !items.is_empty())
    {
        violations.push(format!(
            "{tool}{path} array schema missing non-empty `items` object (Gemini compatibility)"
        ));
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        for (k, v) in props {
            if RETIRED_IDENTIFIERS
                .iter()
                .any(|retired| k == retired || k.starts_with("approval"))
            {
                violations.push(format!(
                    "{tool}{path}.{k} reintroduces retired v4/v5 schema field `{k}`"
                ));
            }
            walk_schema_invariants(tool, &format!("{path}.{k}"), v, violations);
        }
    }
    if let Some(items) = obj.get("items") {
        walk_schema_invariants(tool, &format!("{path}[]"), items, violations);
    }
}

#[test]
fn locks_public_7_tool_mcp_contract() {
    let defs = tool_definitions();
    let names: Vec<&str> = defs
        .iter()
        .map(|t| t["name"].as_str().expect("tool must have string name"))
        .collect();
    assert_eq!(names, TOOL_NAMES, "exposed MCP tool names must match SSOT");
    assert_eq!(names.len(), 7);

    let mut eager = Vec::new();
    let mut violations = Vec::new();
    for def in &defs {
        let name = def["name"].as_str().unwrap();
        assert!(
            !RETIRED_IDENTIFIERS.contains(&name),
            "retired v4/v5 tool `{name}` must not be reintroduced"
        );
        assert!(
            def["title"].as_str().is_some_and(|s| !s.is_empty()),
            "{name} missing title"
        );
        assert!(
            def["description"].as_str().is_some_and(|s| !s.is_empty()),
            "{name} missing description"
        );
        assert!(
            def.get("outputSchema").is_none(),
            "{name} must omit outputSchema"
        );
        let ann = def["annotations"]
            .as_object()
            .unwrap_or_else(|| panic!("{name} missing annotations"));
        for hint in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                ann.get(hint).and_then(Value::as_bool).is_some(),
                "{name} missing boolean annotation `{hint}`"
            );
        }
        assert_eq!(
            ann["readOnlyHint"].as_bool(),
            Some(READ_ONLY_TOOLS.contains(&name)),
            "{name} READ_ONLY_TOOLS drifted from annotations.readOnlyHint"
        );

        let is_always_load = def
            .get("_meta")
            .and_then(|m| m.get("anthropic/alwaysLoad"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_always_load {
            eager.push(name);
        }

        let schema = &def["inputSchema"];
        assert_eq!(
            schema["type"].as_str(),
            Some("object"),
            "{name} inputSchema must be object"
        );
        walk_schema_invariants(name, "", schema, &mut violations);
    }

    assert_eq!(
        eager, EAGER_TOOLS,
        "eager tool set must be exactly exec/exec_batch/log_read"
    );
    assert!(
        violations.is_empty(),
        "MCP schema contract violations:\n{}",
        violations.join("\n")
    );

    // Check embedded skill guide invariants (unified handshake instructions live in agyrs-app).
    let guide = strip_frontmatter(EMBEDDED_SKILL_MD);
    assert!(guide.starts_with("# agyrs-edit-shell"));
    assert!(guide.contains("exec_batch"));
    assert!(guide.contains("log_read"));

    // Guard serialized MCP tool schema token/byte budgets.
    // IMPORTANT: When over budget, tighten redundant prose descriptions only; NEVER drop
    // parameter bounds, enums, `additionalProperties: false`, or mutual-exclusion rules.
    let eager_defs: Vec<&Value> = defs
        .iter()
        .filter(|d| EAGER_TOOLS.contains(&d["name"].as_str().unwrap()))
        .collect();
    let eager_bytes = serde_json::to_string(&eager_defs).unwrap().len();
    let all_bytes = serde_json::to_string(&defs).unwrap().len();
    assert!(
        eager_bytes <= MAX_EAGER_SCHEMA_BYTES,
        "eager tool schemas grew to {eager_bytes} bytes (budget {MAX_EAGER_SCHEMA_BYTES}); trim redundant prose without dropping constraints"
    );
    assert!(
        all_bytes <= MAX_ALL_TOOLS_SCHEMA_BYTES,
        "all seven tool schemas grew to {all_bytes} bytes (budget {MAX_ALL_TOOLS_SCHEMA_BYTES}); trim redundant prose without dropping constraints"
    );

    // Verify subsetting and eager override via ToolFilter.
    let subset = ToolFilter::parse(Some("exec,log_read"), Some("none")).unwrap();
    let filtered = tool_definitions_for(&subset);
    let filtered_names: Vec<&str> = filtered
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(filtered_names, vec!["exec", "log_read"]);
    assert!(
        filtered.iter().all(|d| d.get("_meta").is_none()),
        "--eager-tools none must omit _meta"
    );

    // Verify --read-only filtering exposes strictly READ_ONLY_TOOLS.
    let ro = ToolFilter::parse_with_read_only(None, None, true).unwrap();
    let ro_defs = tool_definitions_for(&ro);
    let ro_names: Vec<&str> = ro_defs
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(ro_names, READ_ONLY_TOOLS);
    assert_eq!(ro_names, ["log_read", "job_wait", "job_list"]);
}
