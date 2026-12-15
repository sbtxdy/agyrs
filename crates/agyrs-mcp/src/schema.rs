use agyrs_core::limits::{DEFAULT_INLINE_MAX_BYTES, HostKind, HostProfile};
use agyrs_core::mcp_proto::DEFAULT_CACHE_TTL_MS;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;

/// A stateless request can supply clientInfo after an initial generic tools/list.
#[derive(Default)]
pub struct ToolListCache([OnceLock<(String, String)>; 3]);

impl ToolListCache {
    pub fn get_or_init(
        &self,
        host: HostProfile,
        build: impl FnOnce(HostProfile) -> Vec<Value>,
    ) -> &(String, String) {
        let slot = match host.kind {
            HostKind::Generic => 0,
            HostKind::Antigravity => 1,
            HostKind::Codex => 2,
        };
        self.0[slot].get_or_init(|| {
            let mut list = json!({"tools": build(host)});
            let legacy = list.to_string();
            list["resultType"] = json!("complete");
            list["ttlMs"] = json!(DEFAULT_CACHE_TTL_MS);
            list["cacheScope"] = json!("public");
            (legacy, list.to_string())
        })
    }
}

/// Merge unified host hints after the code or shell engine has built its definition.
pub fn apply_tool_metadata(value: &mut Value, eager: bool, host: HostProfile) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    let mut meta = match map.remove("_meta") {
        Some(Value::Object(meta)) => meta,
        _ => Map::new(),
    };
    if host.kind == HostKind::Antigravity {
        // The plugin controls preloading. Shell definitions can already carry hints.
        meta.retain(|key, _| !key.starts_with("anthropic/"));
    } else {
        if eager {
            meta.insert("anthropic/alwaysLoad".into(), Value::Bool(true));
        } else {
            meta.remove("anthropic/alwaysLoad");
        }
        if host.inline_max_bytes > DEFAULT_INLINE_MAX_BYTES {
            meta.insert(
                "anthropic/maxResultSizeChars".into(),
                json!(host.inline_max_bytes),
            );
        } else {
            meta.remove("anthropic/maxResultSizeChars");
        }
    }
    if !meta.is_empty() {
        map.insert("_meta".into(), Value::Object(meta));
    }
}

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
