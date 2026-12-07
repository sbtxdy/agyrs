//! MCP `resources/list`, `resources/templates/list`, and `resources/read` handlers exposing
//! the embedded `agyrs-shell` skill document.

use crate::shared::tools::{
    EMBEDDED_SKILL_MD, READ_ONLY_SHELL_GUIDE, SHELL_READ_ONLY_GUIDE_DESCRIPTION,
};
use agyrs_core::mcp_proto::RpcError;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::sync::LazyLock;

pub(crate) const SKILL_RESOURCE_URI: &str = "skill://agyrs-shell/SKILL.md";

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest.as_slice() {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

static SKILL_SHA256: LazyLock<String> = LazyLock::new(|| sha256_hex(EMBEDDED_SKILL_MD.as_bytes()));
static READ_ONLY_SKILL_SHA256: LazyLock<String> =
    LazyLock::new(|| sha256_hex(READ_ONLY_SHELL_GUIDE.as_bytes()));

const FULL_SHELL_GUIDE_DESCRIPTION: &str =
    "Usage rules and examples for agyrs-shell tools (exec, exec_batch, jobs, logs, diagnostics).";

fn resource_payload(can_execute: bool) -> (&'static str, &'static str, &'static str) {
    if can_execute {
        (
            FULL_SHELL_GUIDE_DESCRIPTION,
            EMBEDDED_SKILL_MD,
            SKILL_SHA256.as_str(),
        )
    } else {
        (
            SHELL_READ_ONLY_GUIDE_DESCRIPTION,
            READ_ONLY_SHELL_GUIDE,
            READ_ONLY_SKILL_SHA256.as_str(),
        )
    }
}

/// Build the MCP `resources/list` payload: static embedded `SKILL.md` (or read-only guide when execution is disabled).
pub(crate) fn list_resources(can_execute: bool) -> Value {
    let (description, text, sha256) = resource_payload(can_execute);
    json!({
        "resources": [{
            "uri": SKILL_RESOURCE_URI,
            "name": "agyrs-shell SKILL.md",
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

/// Serve MCP `resources/read` for `skill://agyrs-shell/SKILL.md`.
pub(crate) fn read_resource(uri: &str, can_execute: bool) -> Result<Value, RpcError> {
    if uri == SKILL_RESOURCE_URI {
        let (_, text, _) = resource_payload(can_execute);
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

        let listed = list_resources(true);
        let resources = listed["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0]["uri"], json!(SKILL_RESOURCE_URI));
        assert_eq!(resources[0]["mimeType"], json!("text/markdown"));
        assert_eq!(resources[0]["size"], json!(EMBEDDED_SKILL_MD.len()));
        assert_eq!(
            resources[0]["_meta"]["sha256"],
            json!(SKILL_SHA256.as_str())
        );

        let ro_listed = list_resources(false);
        let ro_resources = ro_listed["resources"].as_array().unwrap();
        assert_eq!(
            ro_resources[0]["description"],
            json!(SHELL_READ_ONLY_GUIDE_DESCRIPTION)
        );
        assert_eq!(ro_resources[0]["size"], json!(READ_ONLY_SHELL_GUIDE.len()));
        assert_eq!(
            ro_resources[0]["_meta"]["sha256"],
            json!(READ_ONLY_SKILL_SHA256.as_str())
        );

        assert_eq!(
            list_resource_templates(),
            json!({ "resourceTemplates": [] })
        );

        let skill = read_resource(SKILL_RESOURCE_URI, true).unwrap();
        assert_eq!(skill["contents"][0]["uri"], json!(SKILL_RESOURCE_URI));
        assert_eq!(skill["contents"][0]["mimeType"], json!("text/markdown"));
        assert_eq!(skill["contents"][0]["text"], json!(EMBEDDED_SKILL_MD));

        let ro_skill = read_resource(SKILL_RESOURCE_URI, false).unwrap();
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
            let err = read_resource(unknown, true).unwrap_err();
            assert_eq!(
                err.code, JSONRPC_RESOURCE_NOT_FOUND,
                "unknown={unknown}, err={err:?}"
            );
        }
    }
}
