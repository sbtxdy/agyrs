use serde_json::{Value, json};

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
