//! Follow Serde's failing path and use the schema for expected types.
//! Serde's original message can include command or stdin text.

use crate::shared::schemas::base_tool_definition;
use agyrs_core::args::value_kind;
use serde_json::Value;
use serde_path_to_error::{Path, Segment};

pub(super) fn argument_error(tool: &str, args: &Value, path: &Path) -> String {
    let Some(definition) = base_tool_definition(tool) else {
        return "Invalid tool arguments.".into();
    };
    let mut schema = &definition["inputSchema"];
    let mut value = args;
    let mut field = String::new();
    let page = tool == "exec_batch" && !args["result_cursor"].is_null();
    for segment in path {
        match segment {
            Segment::Map { key } if schema["type"] == "object" => {
                // Page requests accept only cursor, cwd and options. Never suggest
                // changing a page into an execution request.
                let props = if page
                    && field.is_empty()
                    && !matches!(key.as_str(), "result_cursor" | "cwd" | "options")
                {
                    &Value::Null
                } else {
                    &schema["properties"]
                };
                if !field.is_empty() {
                    field.push('.');
                }
                let Some(child) = props.get(key) else {
                    return unknown_field(value, props, &field, key);
                };
                field.push_str(key);
                schema = child;
                value = &value[key];
            }
            Segment::Seq { index } if schema["type"] == "array" => {
                field.push_str(&format!("[{index}]"));
                schema = &schema["items"];
                value = &value[*index];
            }
            // Enum variants and non-schema keys may themselves be sensitive.
            _ => break,
        }
    }
    if field.is_empty() {
        if args.is_object() {
            match tool {
                "exec_batch" if !page && args.get("commands").is_none() => {
                    return "missing field `commands` (expected an array of command objects)"
                        .into();
                }
                "job_start" if args.get("command").is_none() => {
                    return "missing field `command` (expected a non-empty string)".into();
                }
                _ => {}
            }
        }
        field.push_str("arguments");
    }
    if field.ends_with(".command") && value == "" {
        return format!("{field}: Expected a non-empty command.");
    }
    let actual = value_kind(value);
    if let Some(choices) = schema.get("enum") {
        return format!("{field}: expected one of {choices} (got {actual}).");
    }
    if value.is_u64()
        && let Some(max) = schema["maximum"].as_u64()
    {
        return format!("{field}: expected an integer <= {max} (got {actual}).");
    }
    let expected = match schema["type"].as_str() {
        Some("integer") => "a non-negative integer",
        Some(kind) => kind,
        None => "a valid value",
    };
    format!("{field}: expected {expected} (got {actual}).")
}

fn unknown_field(fields: &Value, props: &Value, path: &str, key: &str) -> String {
    // A malformed key can itself contain arbitrary command text.
    if key.len() > 64
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        || crate::audit::redact_text(key) != key
    {
        return format!("unknown field `{path}<invalid key>`");
    }
    let target = match key {
        "cmd" => Some("command"),
        "jobs" => Some("commands"),
        _ => None,
    };
    let field = format!("unknown field `{path}{key}`");
    if let Some(target) = target
        && props.get(target).is_some()
        && fields.get(target).is_none()
    {
        format!("{field} (did you mean '{target}'?)")
    } else {
        field
    }
}
