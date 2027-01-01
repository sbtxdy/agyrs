//! Cached Shell tool definitions with per-session capabilities and eager metadata.

use crate::shared::limits::{DEFAULT_TIMEOUT_MS, FOREGROUND_MS};
use crate::shared::tools::{SHELL_TOOL_SPECS, ToolFilter};
use serde_json::{Value, json};
use std::sync::LazyLock;

static BASE_TOOL_DEFINITIONS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    SHELL_TOOL_SPECS
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "title": spec.title,
                "description": spec.description,
                "inputSchema": (spec.input_schema)(),
                "annotations": spec.annotations,
            })
        })
        .collect()
});
static DEFAULT_TOOL_DEFINITIONS: LazyLock<Vec<Value>> =
    LazyLock::new(|| tool_definitions_for(&ToolFilter::default()));

/// Return JSON definitions for the tools enabled by `filter`, annotating `_meta.anthropic/alwaysLoad`
/// according to `filter.is_eager`.
pub fn tool_definitions_for(filter: &ToolFilter) -> Vec<Value> {
    filter
        .enabled_tools()
        .iter()
        .filter_map(|name| tool_definition_for(name, filter))
        .collect()
}

pub(crate) fn base_tool_definition(name: &str) -> Option<&'static Value> {
    BASE_TOOL_DEFINITIONS
        .iter()
        .find(|tool| tool["name"] == name)
}

/// Build the same capability-specific schema for the shell server and the unified registry.
pub fn tool_definition_for(name: &str, filter: &ToolFilter) -> Option<Value> {
    if !filter.is_enabled(name) {
        return None;
    }
    let mut tool = base_tool_definition(name)?.clone();
    if filter.is_eager(name) {
        tool["_meta"] = json!({"anthropic/alwaysLoad": true});
    }
    if !filter.is_enabled("job_wait") && matches!(name, "exec" | "exec_batch") {
        let props = &mut tool["inputSchema"]["properties"];
        props.as_object_mut()?.remove("foreground_wait_ms");
        props["timeout_ms"]["maximum"] = json!(FOREGROUND_MS);
        if name == "exec_batch" {
            props["timeout_ms"]["description"] = json!(format!(
                "Runs synchronously for up to {FOREGROUND_MS} ms (default {DEFAULT_TIMEOUT_MS})."
            ));
            let item = &mut props["commands"]["items"]["properties"];
            item["timeout_ms"]["maximum"] = json!(FOREGROUND_MS);
        } else {
            // Fold repeated hints into the synchronous exec and options descriptions.
            for key in ["command", "shell", "cwd", "login", "args", "verify_record"] {
                props[key].as_object_mut()?.remove("description");
            }
            props["timeout_ms"]["description"] = json!(format!("Default {DEFAULT_TIMEOUT_MS}."));
            props["program"]["description"] =
                json!("Local .exe/.cmd/.bat. No shell/login, shells or wrappers.");
            let options = &mut props["options"];
            options["description"] = json!("Per stream. case_sensitive/strip_ansi default on.");
            for key in [
                "tail_bytes",
                "tail_lines",
                "context_lines",
                "case_sensitive",
                "strip_ansi",
                "max_output_bytes",
                "merge_stderr",
                "encoding",
            ] {
                options["properties"][key]
                    .as_object_mut()?
                    .remove("description");
            }
            tool["description"] = json!(
                "Run command (bash default, login=-lc) or program + args (literal, []) synchronously."
            );
        }
    }
    if !filter.is_enabled("log_read") {
        if matches!(name, "exec" | "exec_batch") {
            let props = &mut tool["inputSchema"]["properties"];
            let options = &mut props["options"]["properties"];
            options["verify_compact"]["description"] = json!(
                "Build/test summary. Auto disabled. Forced modes exclude filter_regex/tail_*."
            );
            options["digest"]["description"] =
                json!("Data summary. No forced verify_compact, filter_regex or tail_*.");
            if name == "exec_batch" {
                props["omit_passing_output"]["description"] =
                    json!("Omit output on passing items.");
            }
        }
        match name {
            "exec" if filter.is_enabled("job_wait") => {
                tool["description"] =
                    json!("Run command or program + args. Use job_wait after handoff.");
            }
            "job_wait" => {
                tool["description"] = json!("Wait for exit, unread output, or readiness.")
            }
            _ => {}
        }
    }
    Some(tool)
}

/// Return the cached JSON definitions for all shell MCP tools using the default eager set.
pub fn tool_definitions() -> Vec<Value> {
    DEFAULT_TOOL_DEFINITIONS.clone()
}

/// Look up a single MCP tool definition by its canonical name (using the default eager set).
pub fn tool_definition_by_name(name: &str) -> Option<Value> {
    DEFAULT_TOOL_DEFINITIONS
        .iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        .cloned()
}

/// Explain removed names only in argument objects, never in user-provided data.
pub(crate) fn reject_v3_legacy_keys(tool: &str, val: &Value) -> Result<(), String> {
    fn check(options: &Value, filters: bool) -> Result<(), String> {
        if options.get("output_encoding").is_some() {
            return Err(
                "unknown field 'output_encoding' (removed in v4.0.0, did you mean 'encoding'?)"
                    .into(),
            );
        }
        if filters && options.get("case_insensitive").is_some() {
            return Err(
                "unknown field 'case_insensitive' (removed in v4.0.0, did you mean 'case_sensitive'?) \
                 Invert the boolean when renaming the field.".into(),
            );
        }
        Ok(())
    }
    if matches!(tool, "job_start" | "job_wait") {
        for key in ["case_insensitive", "output_encoding"] {
            if val["ready"].get(key).is_some() {
                return Err(format!(
                    "unknown field '{key}' in ready. Text readiness is retired. Use ready.port for a TCP listener."
                ));
            }
        }
    }
    if matches!(tool, "exec" | "exec_batch" | "log_read" | "job_start") {
        check(&val["options"], tool != "job_start")?;
    }
    if tool == "exec_batch"
        && let Some(commands) = val["commands"].as_array()
    {
        for command in commands {
            check(&command["options"], true)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::limits::MAX_TIMEOUT_MS;
    use crate::shared::tools::TOOL_NAMES;

    #[test]
    fn looks_up_all_canonical_tool_definitions_by_name() {
        for name in TOOL_NAMES {
            let def = tool_definition_by_name(name).expect("canonical tool must exist");
            assert_eq!(def["name"], json!(name));
            assert!(def["inputSchema"].is_object());
        }
        assert!(tool_definition_by_name("unknown_tool").is_none());
        assert!(tool_definition_by_name("doctor").is_none());
    }

    #[test]
    fn job_descriptions_explain_offsets_readiness_and_session_counts() {
        let wait = tool_definition_by_name("job_wait").unwrap();
        let props = &wait["inputSchema"]["properties"];
        let output = props["wait_for_output"]["description"].as_str().unwrap();
        assert!(output.contains("byte offset") && output.contains("current end"));
        let include = props["include_output"]["description"].as_str().unwrap();
        assert!(include.contains("true except for ready without offsets"));
        assert!(include.contains("diagnostic tail on exit or timeout"));

        let list = tool_definition_by_name("job_list").unwrap();
        let status = list["inputSchema"]["properties"]["status"]["description"]
            .as_str()
            .unwrap();
        assert!(status.contains("default all") && status.contains("session-wide"));
    }

    #[test]
    fn handoff_schema_tracks_wait_and_log_capabilities_independently() {
        for tools in [
            "exec,exec_batch",
            "exec,exec_batch,job_wait",
            "exec,exec_batch,job_wait,log_read",
        ] {
            let filter = ToolFilter::parse(Some(tools), None).unwrap();
            let wait = filter.is_enabled("job_wait");
            for def in tool_definitions_for(&filter) {
                let wire = def.to_string();
                if !filter.is_enabled("log_read") {
                    assert!(!wire.contains("log_read"), "{wire}");
                    assert!(!wire.contains("log_id"), "{wire}");
                }
                if !matches!(def["name"].as_str(), Some("exec" | "exec_batch")) {
                    continue;
                }
                let props = &def["inputSchema"]["properties"];
                assert_eq!(props.get("foreground_wait_ms").is_some(), wait);
                let cap = if wait { MAX_TIMEOUT_MS } else { FOREGROUND_MS };
                assert_eq!(props["timeout_ms"]["maximum"], cap);
                if let Some(commands) = props.get("commands") {
                    assert_eq!(
                        commands["items"]["properties"]["timeout_ms"]["maximum"],
                        cap
                    );
                }
                if !wait {
                    assert!(
                        !wire.contains("handoff") && !wire.contains("job_wait"),
                        "{wire}"
                    );
                    assert!(wire.contains("synchronous"), "{wire}");
                }
            }
        }
    }

    #[test]
    fn exec_batch_item_options_omits_nested_descriptions_while_preserving_constraints() {
        let exec_def = tool_definition_by_name("exec").expect("exec must exist");
        let batch_def = tool_definition_by_name("exec_batch").expect("exec_batch must exist");

        let full_props = exec_def["inputSchema"]["properties"]["options"]["properties"]
            .as_object()
            .expect("exec options properties");
        let top_batch_props = batch_def["inputSchema"]["properties"]["options"]["properties"]
            .as_object()
            .expect("exec_batch top-level options properties");
        assert_eq!(top_batch_props, full_props);

        let item_opts =
            &batch_def["inputSchema"]["properties"]["commands"]["items"]["properties"]["options"];
        assert_eq!(item_opts["additionalProperties"], json!(false));
        let compact_props = item_opts["properties"]
            .as_object()
            .expect("commands[].options properties");
        assert_eq!(compact_props.len(), full_props.len());
        for (key, full_val) in full_props {
            let compact_val = compact_props.get(key).expect("same option key");
            let mut stripped = full_val.clone();
            stripped.as_object_mut().unwrap().remove("description");
            assert_eq!(compact_val, &stripped, "mismatch for key {key}");
            assert!(compact_val.get("description").is_none());
        }
    }
}
