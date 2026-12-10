//! MCP `resources/list`, `resources/templates/list`, and `resources/read` handlers exposing
//! the embedded `agyrs-edit-shell` skill document.

use crate::shared::tools::{
    EMBEDDED_SKILL_MD, ToolFilter, inspection_guide_body, inspection_guide_description,
};
use agyrs_core::mcp_proto::RpcError;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::LazyLock;

pub(crate) const SKILL_RESOURCE_URI: &str = "skill://agyrs-edit-shell/SKILL.md";

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest.as_slice() {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

static SKILL_SHA256: LazyLock<String> = LazyLock::new(|| sha256_hex(EMBEDDED_SKILL_MD.as_bytes()));

const FULL_SHELL_GUIDE_DESCRIPTION: &str = "Usage rules and examples for agyrs-edit-shell tools (exec, exec_batch, jobs, logs, diagnostics).";

fn resource_text(filter: &ToolFilter) -> Cow<'static, str> {
    if filter.can_execute() {
        Cow::Borrowed(EMBEDDED_SKILL_MD)
    } else {
        inspection_guide_body(filter)
    }
}

pub(crate) fn list_resources(filter: &ToolFilter) -> Value {
    let text = resource_text(filter);
    let (description, sha256) = if filter.can_execute() {
        (
            Cow::Borrowed(FULL_SHELL_GUIDE_DESCRIPTION),
            Cow::Borrowed(SKILL_SHA256.as_str()),
        )
    } else {
        (
            inspection_guide_description(filter),
            Cow::Owned(sha256_hex(text.as_bytes())),
        )
    };
    json!({
        "resources": [{
            "uri": SKILL_RESOURCE_URI,
            "name": "agyrs-edit-shell SKILL.md",
            "description": description,
            "mimeType": "text/markdown",
            "size": text.len(),
            "_meta": {
                "sha256": sha256,
            },
        }]
    })
}

/// Build the MCP `resources/templates/list` payload (no dynamic resource templates).
pub(crate) fn list_resource_templates() -> Value {
    json!({ "resourceTemplates": [] })
}

/// Serve MCP `resources/read` for `skill://agyrs-edit-shell/SKILL.md`.
pub(crate) fn read_resource(uri: &str, filter: &ToolFilter) -> Result<Value, RpcError> {
    if uri == SKILL_RESOURCE_URI {
        let text = resource_text(filter);
        return Ok(json!({
            "contents": [{
                "uri": SKILL_RESOURCE_URI,
                "mimeType": "text/markdown",
                "text": text,
            }]
        }));
    }

    Err(RpcError::resource_not_found(format!(
        "Resource not found: {uri}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::tools::{READ_ONLY_SHELL_GUIDE, SHELL_READ_ONLY_GUIDE_DESCRIPTION};
    use agyrs_core::mcp_proto::JSONRPC_RESOURCE_NOT_FOUND;

    #[test]
    fn lists_and_reads_embedded_skill_and_rejects_log_uris() {
        // SHA-256 is 64 lowercase hex characters.
        assert_eq!(SKILL_SHA256.len(), 64);
        assert!(
            SKILL_SHA256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        let full = ToolFilter::default();
        let read_only = ToolFilter::parse_with_read_only(None, None, true).unwrap();
        let listed = list_resources(&full);
        let resources = listed["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0]["uri"], json!(SKILL_RESOURCE_URI));
        assert_eq!(resources[0]["mimeType"], json!("text/markdown"));
        assert_eq!(resources[0]["size"], json!(EMBEDDED_SKILL_MD.len()));
        assert_eq!(
            resources[0]["_meta"]["sha256"],
            json!(SKILL_SHA256.as_str())
        );

        let ro_listed = list_resources(&read_only);
        let ro_resources = ro_listed["resources"].as_array().unwrap();
        assert_eq!(
            ro_resources[0]["description"],
            json!(SHELL_READ_ONLY_GUIDE_DESCRIPTION)
        );
        assert_eq!(ro_resources[0]["size"], json!(READ_ONLY_SHELL_GUIDE.len()));
        assert_eq!(
            ro_resources[0]["_meta"]["sha256"],
            json!(sha256_hex(READ_ONLY_SHELL_GUIDE.as_bytes()))
        );

        assert_eq!(
            list_resource_templates(),
            json!({ "resourceTemplates": [] })
        );

        let skill = read_resource(SKILL_RESOURCE_URI, &full).unwrap();
        assert_eq!(skill["contents"][0]["uri"], json!(SKILL_RESOURCE_URI));
        assert_eq!(skill["contents"][0]["mimeType"], json!("text/markdown"));
        assert_eq!(skill["contents"][0]["text"], json!(EMBEDDED_SKILL_MD));

        let ro_skill = read_resource(SKILL_RESOURCE_URI, &read_only).unwrap();
        assert_eq!(
            ro_skill["contents"][0]["text"],
            json!(READ_ONLY_SHELL_GUIDE)
        );

        assert_eq!(JSONRPC_RESOURCE_NOT_FOUND, -32002);
        for unknown in [
            "agyrs-shell://logs/log-abc123",
            "agyrs-shell://logs/job-1?stream=stdout&offset=0&limit=64",
            "agyrs-shell://logs/",
            "file:///C:/Windows/win.ini",
            "skill://other/SKILL.md",
            "",
        ] {
            let err = read_resource(unknown, &full).unwrap_err();
            assert_eq!(
                err.code, JSONRPC_RESOURCE_NOT_FOUND,
                "unknown={unknown}, err={err:?}"
            );
        }
    }
}
