//! Embedded MCP Apps UI resources (`ui://agyrs/*`) and app-only backend tool specifications.

use agyrs_core::env_flags::read_optional_env_bool;
use agyrs_shell::mcp::sha256_hex;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub const UI_WORKBENCH_URI: &str = "ui://agyrs/workbench";
pub const UI_INLINE_CARD_URI: &str = "ui://agyrs/inline-card";
pub const UI_MIME_TYPE: &str = "text/html;profile=mcp-app";
pub const UI_EXTENSION_ID: &str = "io.modelcontextprotocol/ui";

const WORKBENCH_HTML: &str = include_str!("../assets/workbench.html");
const INLINE_CARD_HTML: &str = include_str!("../assets/inline-card.html");

struct UiResourceSpec {
    uri: &'static str,
    name: &'static str,
    description: &'static str,
    html: &'static str,
}

const UI_RESOURCES: [UiResourceSpec; 2] = [
    UiResourceSpec {
        uri: UI_WORKBENCH_URI,
        name: "agyrs Workbench",
        description: "Interactive side-pane workbench for checkpoint time-travel, dependency/impact navigation, workspace index, and lazy LSP controls.",
        html: WORKBENCH_HTML,
    },
    UiResourceSpec {
        uri: UI_INLINE_CARD_URI,
        name: "agyrs Inline Card",
        description: "Collapsible inline diff and impact preview card for apply_edits and analyze.",
        html: INLINE_CARD_HTML,
    },
];

static UI_RESOURCE_SHA256: LazyLock<[String; 2]> = LazyLock::new(|| {
    [
        sha256_hex(WORKBENCH_HTML.as_bytes()),
        sha256_hex(INLINE_CARD_HTML.as_bytes()),
    ]
});

/// Returns `true` unless `AGYRS_MCP_APPS` explicitly disables MCP Apps (`0`/`false`/`no`/`off`).
pub fn mcp_apps_enabled() -> bool {
    read_optional_env_bool("AGYRS_MCP_APPS") != Ok(Some(false))
}

/// Lists embedded `ui://agyrs/*` MCP App HTML resources.
pub fn list_ui_resources() -> Vec<Value> {
    UI_RESOURCES
        .iter()
        .enumerate()
        .map(|(idx, spec)| {
            json!({
                "uri": spec.uri,
                "name": spec.name,
                "description": spec.description,
                "mimeType": UI_MIME_TYPE,
                "size": spec.html.len(),
                "_meta": {
                    "sha256": UI_RESOURCE_SHA256[idx].as_str(),
                    "ui": {
                        "prefersBorder": false,
                        "csp": {
                            "connectDomains": [],
                            "resourceDomains": [],
                        },
                    },
                },
            })
        })
        .collect()
}

/// Reads an embedded `ui://agyrs/*` resource when `uri` matches.
pub fn read_ui_resource(uri: &str) -> Option<Value> {
    let spec = UI_RESOURCES.iter().find(|spec| spec.uri == uri)?;
    Some(json!({
        "contents": [{
            "uri": spec.uri,
            "mimeType": UI_MIME_TYPE,
            "text": spec.html,
            "_meta": {
                "ui": {
                    "prefersBorder": false,
                    "csp": {
                        "connectDomains": [],
                        "resourceDomains": [],
                    },
                },
            },
        }]
    }))
}

#[derive(Clone, Copy)]
pub struct UiToolSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub read_only: bool,
    pub destructive: bool,
    pub resource_uri: Option<&'static str>,
    pub entrypoint: Option<&'static str>,
    pub schema: fn() -> Value,
}

impl UiToolSpec {
    pub fn definition(&self) -> Value {
        let mut ui_meta = serde_json::Map::new();
        ui_meta.insert("visibility".to_string(), json!(["app"]));
        if let Some(uri) = self.resource_uri {
            ui_meta.insert("resourceUri".to_string(), json!(uri));
        }

        let mut meta = serde_json::Map::new();
        meta.insert("ui".to_string(), Value::Object(ui_meta));
        if let Some(entrypoint) = self.entrypoint {
            meta.insert(
                "com.google.antigravity/ui".to_string(),
                json!({
                    "entrypoints": [{
                        "type": entrypoint,
                        "title": "agyrs Workbench",
                    }]
                }),
            );
        }

        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": (self.schema)(),
            "annotations": {
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "idempotentHint": self.read_only,
                "openWorldHint": false,
            },
            "_meta": Value::Object(meta),
        })
    }
}

fn schema_workbench_overview() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "cwd": { "type": "string", "description": "Optional workspace root directory." },
            "session_id": { "type": "string", "description": "Optional checkpoint session scope ID." },
        },
    })
}

fn schema_checkpoint_timeline() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "cwd": { "type": "string", "description": "Optional workspace root directory." },
            "session_id": { "type": "string", "description": "Optional checkpoint session scope ID." },
        },
    })
}

fn schema_checkpoint_diff() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["target"],
        "properties": {
            "target": { "type": "string", "description": "Transaction ID (e.g. t001), label, or baseline." },
            "paths": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional relative file paths to filter the diff preview."
            },
            "cwd": { "type": "string", "description": "Optional workspace root directory." },
            "session_id": { "type": "string", "description": "Optional checkpoint session scope ID." },
        },
    })
}

fn schema_checkpoint_rollback() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["target"],
        "properties": {
            "target": { "type": "string", "description": "Transaction ID (e.g. t001), label, or baseline." },
            "paths": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional subset of paths for per-file rollback."
            },
            "dry_run": { "type": "boolean", "description": "Preview rollback without writing disk files." },
            "cwd": { "type": "string", "description": "Optional workspace root directory." },
            "session_id": { "type": "string", "description": "Optional checkpoint session scope ID." },
        },
    })
}

fn schema_dep_graph() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "paths": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Seed files or directories for the dependency graph."
            },
            "direction": {
                "type": "string",
                "enum": ["deps", "rdeps", "both"],
                "description": "Traversal direction."
            },
            "depth": { "type": "integer", "description": "Traversal depth (1-3)." },
            "detect_cycles": { "type": "boolean", "description": "Detect dependency cycles." },
            "include_external": { "type": "boolean", "description": "Include external module imports." },
            "exclude_tests": { "type": "boolean", "description": "Exclude conventional test files." },
            "max_chars": { "type": "integer", "description": "Optional output character budget." },
            "cwd": { "type": "string", "description": "Optional workspace root directory." },
        },
    })
}

fn schema_diff_impact() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "base": { "type": "string", "description": "Git base ref or range for diff analysis." },
            "staged": { "type": "boolean", "description": "Analyze staged git index changes." },
            "paths": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional path filter."
            },
            "with_callers": { "type": "boolean", "description": "Include cross-file caller hits." },
            "with_tests": { "type": "boolean", "description": "Include suggested affected tests." },
            "max_callers_per_symbol": { "type": "integer", "description": "Maximum caller hits per changed symbol." },
            "max_chars": { "type": "integer", "description": "Optional output character budget." },
            "cwd": { "type": "string", "description": "Optional workspace root directory." },
        },
    })
}

fn schema_runtime_control() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["action"],
        "properties": {
            "action": {
                "type": "string",
                "enum": [
                    "refresh_index",
                    "clear_diff_cache",
                    "lsp_status",
                    "lsp_warmup",
                    "lsp_restart",
                    "lsp_stop"
                ],
                "description": "Runtime index or LSP control operation."
            },
            "language": {
                "type": "string",
                "enum": ["rust", "typescript", "python", "go"],
                "description": "Target language for LSP warmup/restart/stop."
            },
            "path": { "type": "string", "description": "Optional file path inside target project root." },
            "cwd": { "type": "string", "description": "Optional workspace root directory." },
        },
    })
}

pub const UI_APP_TOOL_SPECS: [UiToolSpec; 7] = [
    UiToolSpec {
        name: "ui_workbench_overview",
        title: "agyrs Workbench Overview",
        description: "App-only workbench entrypoint returning workspace index, checkpoint timeline, and lazy LSP status.",
        read_only: true,
        destructive: false,
        resource_uri: Some(UI_WORKBENCH_URI),
        entrypoint: Some("aux_pane"),
        schema: schema_workbench_overview,
    },
    UiToolSpec {
        name: "ui_checkpoint_timeline",
        title: "Checkpoint Timeline",
        description: "App-only checkpoint transaction timeline query.",
        read_only: true,
        destructive: false,
        resource_uri: None,
        entrypoint: None,
        schema: schema_checkpoint_timeline,
    },
    UiToolSpec {
        name: "ui_checkpoint_diff",
        title: "Checkpoint Diff Preview",
        description: "App-only unified diff preview for a checkpoint transaction or label.",
        read_only: true,
        destructive: false,
        resource_uri: None,
        entrypoint: None,
        schema: schema_checkpoint_diff,
    },
    UiToolSpec {
        name: "ui_checkpoint_rollback",
        title: "Checkpoint Rollback",
        description: "App-only per-file or batch checkpoint rollback executed through CAS safety checks.",
        read_only: false,
        destructive: true,
        resource_uri: None,
        entrypoint: None,
        schema: schema_checkpoint_rollback,
    },
    UiToolSpec {
        name: "ui_dep_graph",
        title: "Workbench Dependency Graph",
        description: "App-only structured dependency graph query for the interactive workbench.",
        read_only: true,
        destructive: false,
        resource_uri: None,
        entrypoint: None,
        schema: schema_dep_graph,
    },
    UiToolSpec {
        name: "ui_diff_impact",
        title: "Workbench Diff Impact",
        description: "App-only structured diff impact query for the interactive workbench.",
        read_only: true,
        destructive: false,
        resource_uri: None,
        entrypoint: None,
        schema: schema_diff_impact,
    },
    UiToolSpec {
        name: "ui_runtime_control",
        title: "Runtime & LSP Control",
        description: "App-only workspace index refresh, diff cache clear, and lazy LSP lifecycle actions.",
        read_only: false,
        destructive: false,
        resource_uri: None,
        entrypoint: None,
        schema: schema_runtime_control,
    },
];

pub fn find_ui_tool_spec(raw: &str) -> Option<&'static UiToolSpec> {
    let name = raw.strip_prefix("agyrs_agyrs_").unwrap_or(raw);
    UI_APP_TOOL_SPECS.iter().find(|spec| spec.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_gemini_clean_schema(tool: &str, path: &str, node: &Value) {
        match node {
            Value::Object(map) => {
                for forbidden in ["oneOf", "anyOf", "$ref", "prefixItems"] {
                    assert!(
                        !map.contains_key(forbidden),
                        "{tool}.{path} must not contain {forbidden}"
                    );
                }
                if map.get("type").and_then(Value::as_str) == Some("array") {
                    assert!(
                        map.get("items")
                            .and_then(Value::as_object)
                            .is_some_and(|i| !i.is_empty()),
                        "{tool}.{path} array schema must declare non-empty items"
                    );
                }
                if let Some(props) = map.get("properties").and_then(Value::as_object) {
                    for key in props.keys() {
                        assert!(
                            !key.bytes().any(|b| b.is_ascii_uppercase()),
                            "{tool}.{path}.{key} must be snake_case"
                        );
                    }
                }
                for (k, v) in map {
                    assert_gemini_clean_schema(tool, &format!("{path}.{k}"), v);
                }
            }
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    assert_gemini_clean_schema(tool, &format!("{path}[{idx}]"), item);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn ui_app_tool_specs_are_app_only_and_gemini_valid() {
        assert_eq!(UI_APP_TOOL_SPECS.len(), 7);
        for spec in &UI_APP_TOOL_SPECS {
            let def = spec.definition();
            assert_eq!(def["_meta"]["ui"]["visibility"], json!(["app"]));
            assert!(def["title"].as_str().is_some_and(|s| !s.is_empty()));
            assert_gemini_clean_schema(spec.name, "inputSchema", &def["inputSchema"]);
        }
        let overview = UI_APP_TOOL_SPECS[0].definition();
        assert_eq!(overview["_meta"]["ui"]["resourceUri"], UI_WORKBENCH_URI);
        assert_eq!(
            overview["_meta"]["com.google.antigravity/ui"]["entrypoints"][0]["type"],
            "aux_pane"
        );
    }

    #[test]
    fn embedded_html_resources_are_self_contained_without_external_links() {
        let resources = list_ui_resources();
        assert_eq!(resources.len(), 2);
        for uri in [UI_WORKBENCH_URI, UI_INLINE_CARD_URI] {
            let read = read_ui_resource(uri).expect("embedded resource");
            let text = read["contents"][0]["text"].as_str().expect("html text");
            assert!(text.contains("<!doctype html>"));
            assert!(!text.contains("<script src="), "{uri} has external script");
            assert!(!text.contains("<link href="), "{uri} has external link");
            assert_eq!(read["contents"][0]["mimeType"], UI_MIME_TYPE);
        }
    }
}
