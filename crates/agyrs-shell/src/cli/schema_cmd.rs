//! `agyrs schema [TOOL] [--pretty]` CLI introspection backed directly by Tier 0 `shared::schemas`.

use crate::shared::schemas::{tool_definition_by_name, tool_definitions};
use crate::shared::tools::TOOL_NAMES;
use clap::Args;
use serde_json::{Value, json};

/// CLI flags for `agyrs schema`.
#[derive(Debug, Clone, Default, Args)]
pub struct SchemaArgs {
    /// Optional MCP tool name or hyphenated CLI alias
    #[arg(value_name = "TOOL")]
    pub tool: Option<String>,
    /// Pretty-print JSON output
    #[arg(long)]
    pub pretty: bool,
}

/// Resolve either a canonical MCP tool name or its hyphenated CLI alias to a canonical tool name.
pub(crate) fn resolve_schema_tool_name(raw: &str) -> Option<&'static str> {
    match raw {
        "exec" => Some("exec"),
        "exec_batch" | "exec-batch" => Some("exec_batch"),
        "job_start" | "job-start" => Some("job_start"),
        "log_read" | "log-read" => Some("log_read"),
        "job_wait" | "job-wait" => Some("job_wait"),
        "job_list" | "job-list" => Some("job_list"),
        "job_kill" | "job-kill" => Some("job_kill"),
        // `job_write` was retired in v6. Keep it out of the schema catalog so
        // strict clients cannot discover an interactive stdin contract.
        _ => None,
    }
}

/// Render either the full `{"tools":[...]}` catalog or one matching tool definition as JSON.
pub(crate) fn render_schema_json(tool: Option<&str>, pretty: bool) -> Result<String, String> {
    let payload: Value = match tool {
        None => json!({ "tools": tool_definitions() }),
        Some(raw) => {
            let Some(canonical) = resolve_schema_tool_name(raw) else {
                return Err(format!(
                    "Unknown tool `{raw}`. Valid tools: {}",
                    TOOL_NAMES.join(", ")
                ));
            };
            tool_definition_by_name(canonical).ok_or_else(|| {
                format!(
                    "Unknown tool `{raw}`. Valid tools: {}",
                    TOOL_NAMES.join(", ")
                )
            })?
        }
    };

    if pretty {
        serde_json::to_string_pretty(&payload)
    } else {
        serde_json::to_string(&payload)
    }
    .map_err(|err| format!("Failed to serialize tool schema: {err}"))
}

/// CLI entrypoint for `agyrs schema [TOOL] [--pretty]`.
pub fn run_schema(args: SchemaArgs) -> Result<i32, String> {
    let output = render_schema_json(args.tool.as_deref(), args.pretty)?;
    println!("{output}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_tools_compact_and_pretty() {
        let compact = render_schema_json(None, false).unwrap();
        assert!(!compact.contains('\n'));
        let parsed: Value = serde_json::from_str(&compact).unwrap();
        let tools = parsed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 7);
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, TOOL_NAMES);

        let pretty = render_schema_json(None, true).unwrap();
        assert!(pretty.contains('\n'));
        let parsed_pretty: Value = serde_json::from_str(&pretty).unwrap();
        assert_eq!(parsed_pretty, parsed);
    }

    #[test]
    fn resolves_canonical_names_and_hyphenated_aliases() {
        let alias_pairs = [
            ("exec", "exec"),
            ("exec-batch", "exec_batch"),
            ("job-start", "job_start"),
            ("log-read", "log_read"),
            ("job-wait", "job_wait"),
            ("job-list", "job_list"),
            ("job-kill", "job_kill"),
        ];

        for (alias, canonical) in alias_pairs {
            assert_eq!(resolve_schema_tool_name(alias), Some(canonical));
            assert_eq!(resolve_schema_tool_name(canonical), Some(canonical));
            let via_alias: Value =
                serde_json::from_str(&render_schema_json(Some(alias), false).unwrap()).unwrap();
            let via_canon: Value =
                serde_json::from_str(&render_schema_json(Some(canonical), false).unwrap()).unwrap();
            assert_eq!(via_alias, via_canon);
            assert_eq!(via_alias["name"], json!(canonical));
            assert!(via_alias["inputSchema"].is_object());
        }
    }

    #[test]
    fn rejects_unknown_tool_name_listing_all_valid_tools() {
        let err = render_schema_json(Some("not-a-tool"), false).unwrap_err();
        assert!(err.contains("not-a-tool"), "err={err}");
        for valid in TOOL_NAMES {
            assert!(err.contains(valid), "err missing {valid}: {err}");
        }
    }
}
