use serde_json::{Value, json};

pub fn page(tool: &str, arguments: Value, remaining: u64) -> Value {
    json!({
        "cursor": {"tool":tool, "arguments":arguments},
        "remaining":remaining,
        "complete":false
    })
}

pub fn end(complete: bool) -> Value {
    json!({"cursor": null, "remaining": complete.then_some(0), "complete":complete})
}

pub fn overhead(metadata: &Value) -> usize {
    metadata.to_string().len() + 24
}
