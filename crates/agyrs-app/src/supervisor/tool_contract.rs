//! Separate changes to the visible tool listing from incompatible worker contracts.

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolsDigest {
    // Description and ordering changes still require a tools/list_changed event.
    listing: [u8; 32],
    pub(super) contract: Option<[u8; 32]>,
}

// Only strip JSON Schema annotations. A property named "description", a
// literal in an enum or default, and tool metadata are part of the contract.
fn strip_schema_descriptions(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    object.remove("description");
    for (key, value) in object {
        match key.as_str() {
            "properties" | "patternProperties" | "dependentSchemas" | "dependencies"
            | "definitions" | "$defs" => {
                if let Some(map) = value.as_object_mut() {
                    for child in map.values_mut() {
                        strip_schema_descriptions(child);
                    }
                }
            }
            "items" | "prefixItems" | "allOf" | "anyOf" | "oneOf" if value.is_array() => {
                if let Some(children) = value.as_array_mut() {
                    for child in children {
                        strip_schema_descriptions(child);
                    }
                }
            }
            "items"
            | "not"
            | "if"
            | "then"
            | "else"
            | "contains"
            | "propertyNames"
            | "additionalProperties"
            | "additionalItems"
            | "unevaluatedProperties"
            | "unevaluatedItems"
            | "contentSchema" => strip_schema_descriptions(value),
            _ => {}
        }
    }
}

fn contract_digest(tools: &[Value]) -> Option<[u8; 32]> {
    let mut signatures = std::collections::BTreeMap::new();
    for tool in tools {
        let name = tool.get("name")?.as_str()?;
        let input = tool.get("inputSchema")?.as_object()?;
        let mut signature = json!([
            input,
            tool.get("outputSchema"),
            tool.get("annotations"),
            tool.get("execution"),
            tool.get("_meta")
        ]);
        strip_schema_descriptions(&mut signature[0]);
        strip_schema_descriptions(&mut signature[1]);
        signature.sort_all_objects();
        if name.is_empty() || name.trim() != name || signatures.insert(name, signature).is_some() {
            return None;
        }
    }
    Some(agyrs_core::rev::sha256_bytes(
        &serde_json::to_vec(&signatures).ok()?,
    ))
}

pub fn compute_tools_digest(tools: Option<&Value>) -> Option<ToolsDigest> {
    let arr = tools?.as_array()?;
    Some(ToolsDigest {
        listing: agyrs_core::rev::sha256_bytes(&serde_json::to_vec(arr).ok()?),
        contract: contract_digest(arr),
    })
}
