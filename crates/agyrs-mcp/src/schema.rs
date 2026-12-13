use serde_json::{Map, Value, json};

pub(crate) fn tool_annotations(read_only: bool) -> Value {
    tool_annotations_with_open_world(read_only, false)
}

pub(crate) fn tool_annotations_with_open_world(read_only: bool, open_world: bool) -> Value {
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": !read_only,
        "idempotentHint": read_only,
        "openWorldHint": open_world
    })
}

pub(crate) fn s_str(desc: impl Into<String>) -> Value {
    json!({ "type": "string", "description": desc.into() })
}

pub(crate) fn s_bool(desc: impl Into<String>) -> Value {
    json!({ "type": "boolean", "description": desc.into() })
}

pub(crate) fn s_enum(vals: &[&str], desc: impl Into<String>) -> Value {
    json!({ "type": "string", "enum": vals, "description": desc.into() })
}

pub(crate) fn s_int(min: usize, max: Option<usize>, desc: impl Into<String>) -> Value {
    let mut obj = Map::new();
    obj.insert("type".to_string(), json!("integer"));
    obj.insert("minimum".to_string(), json!(min));
    if let Some(m) = max {
        obj.insert("maximum".to_string(), json!(m));
    }
    obj.insert("description".to_string(), json!(desc.into()));
    Value::Object(obj)
}

pub(crate) fn s_str_array(min: Option<usize>, max: usize, desc: impl Into<String>) -> Value {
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
