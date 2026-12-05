//! MCP `resources/list`, `resources/templates/list`, and `resources/read` handlers exposing
//! the embedded `agyrs-shell` skill document and bounded session job/log streams.

use crate::session::{ExecutionService, StreamSelection};
use crate::shared::limits::{MAX_RESOURCE_LOG_BYTES, RESOURCE_LOG_NOTICE_RESERVE_BYTES};
use crate::shared::settings::configured_preview_bytes;
use crate::shared::tools::EMBEDDED_SKILL_MD;
use agyrs_core::mcp_proto::RpcError;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::sync::LazyLock;

pub(crate) const SKILL_RESOURCE_URI: &str = "skill://agyrs-shell/SKILL.md";
const LOG_URI_PREFIX: &str = "agyrs-shell://logs/";
const LOG_URI_TEMPLATE: &str = "agyrs-shell://logs/{id}";

static SKILL_SHA256: LazyLock<String> = LazyLock::new(|| {
    let digest = Sha256::digest(EMBEDDED_SKILL_MD.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LogResourceQuery {
    stream: StreamSelection,
    offset: usize,
    limit: usize,
    explicit_limit: bool,
    tail: bool,
}

fn default_resource_log_limit() -> usize {
    configured_preview_bytes().min(MAX_RESOURCE_LOG_BYTES)
}

impl Default for LogResourceQuery {
    fn default() -> Self {
        Self {
            stream: StreamSelection::Both,
            offset: 0,
            limit: default_resource_log_limit(),
            explicit_limit: false,
            tail: false,
        }
    }
}

fn is_valid_log_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
        && !id.contains('#')
        && !id.chars().any(char::is_control)
}

fn parse_unsigned_decimal(raw: &str, key: &str) -> Result<usize, RpcError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RpcError::invalid_params(format!(
            "Invalid `{key}` query value `{raw}`: expected a non-negative integer."
        )));
    }
    raw.parse::<usize>().map_err(|_| {
        RpcError::invalid_params(format!(
            "Invalid `{key}` query value `{raw}`: integer out of range."
        ))
    })
}

fn parse_log_query(query: Option<&str>) -> Result<LogResourceQuery, RpcError> {
    let mut parsed = LogResourceQuery::default();
    let Some(raw_query) = query else {
        return Ok(parsed);
    };
    if raw_query.is_empty() {
        return Ok(parsed);
    }
    if raw_query.contains('#') {
        return Err(RpcError::invalid_params(
            "Fragment identifiers are not supported in resource query parameters.",
        ));
    }

    let mut seen_stream = false;
    let mut seen_offset = false;
    let mut seen_limit = false;
    let mut seen_tail = false;

    for pair in raw_query.split('&') {
        if pair.is_empty() {
            return Err(RpcError::invalid_params(
                "Empty query parameter in resource URI.",
            ));
        }
        let Some((key, val)) = pair.split_once('=') else {
            return Err(RpcError::invalid_params(format!(
                "Malformed query parameter `{pair}`: expected `key=value`."
            )));
        };
        match key {
            "stream" => {
                if seen_stream {
                    return Err(RpcError::invalid_params(
                        "Duplicate `stream` query parameter.",
                    ));
                }
                seen_stream = true;
                parsed.stream = match val {
                    "stdout" => StreamSelection::Stdout,
                    "stderr" => StreamSelection::Stderr,
                    "both" => StreamSelection::Both,
                    _ => {
                        return Err(RpcError::invalid_params(format!(
                            "Invalid `stream` value `{val}`: expected `stdout`, `stderr`, or `both`."
                        )));
                    }
                };
            }
            "offset" => {
                if seen_offset {
                    return Err(RpcError::invalid_params(
                        "Duplicate `offset` query parameter.",
                    ));
                }
                seen_offset = true;
                parsed.offset = parse_unsigned_decimal(val, "offset")?;
            }
            "limit" => {
                if seen_limit {
                    return Err(RpcError::invalid_params(
                        "Duplicate `limit` query parameter.",
                    ));
                }
                seen_limit = true;
                let n = parse_unsigned_decimal(val, "limit")?;
                if n == 0 {
                    return Err(RpcError::invalid_params(format!(
                        "Invalid `limit` value `0`: expected between 1 and {MAX_RESOURCE_LOG_BYTES}."
                    )));
                }
                parsed.limit = n.min(MAX_RESOURCE_LOG_BYTES);
                parsed.explicit_limit = true;
            }
            "tail" => {
                if seen_tail {
                    return Err(RpcError::invalid_params(
                        "Duplicate `tail` query parameter.",
                    ));
                }
                seen_tail = true;
                parsed.tail = match val {
                    "1" | "true" => true,
                    "0" | "false" => false,
                    _ => {
                        return Err(RpcError::invalid_params(format!(
                            "Invalid `tail` value `{val}`: expected `1`, `true`, `0`, or `false`."
                        )));
                    }
                };
            }
            other => {
                return Err(RpcError::invalid_params(format!(
                    "Unknown query parameter `{other}` (supported: stream, offset, limit, tail)."
                )));
            }
        }
    }

    if parsed.tail && seen_offset && parsed.offset > 0 {
        return Err(RpcError::invalid_params(
            "Cannot combine `tail=true` with a non-zero `offset` query parameter.",
        ));
    }

    Ok(parsed)
}

/// Build the MCP `resources/list` payload: static embedded `SKILL.md` only.
/// Session logs remain readable by explicit handle via `resources/templates/list` + `resources/read`
/// (`agyrs-shell://logs/{id}`) so a shared MCP process never leaks cross-workspace log history.
pub(crate) fn list_resources() -> Value {
    json!({
        "resources": [{
            "uri": SKILL_RESOURCE_URI,
            "name": "agyrs-shell SKILL.md",
            "description": "Usage rules and examples for agyrs-shell tools (exec, exec_batch, jobs, logs, diagnostics).",
            "mimeType": "text/markdown",
            "size": EMBEDDED_SKILL_MD.len(),
            "_meta": {
                "sha256": SKILL_SHA256.as_str(),
            },
        }]
    })
}

/// Build the MCP `resources/templates/list` payload advertising bounded session log streams.
pub(crate) fn list_resource_templates() -> Value {
    json!({
        "resourceTemplates": [{
            "uriTemplate": LOG_URI_TEMPLATE,
            "name": "Session Log Stream",
            "description": format!(
                "Bounded output for a session job_id or log_id. Supports optional query `?stream=stdout|stderr|both&offset=<N>&limit=<N>&tail=1|true|0|false` (defaults to configured preview budget; `tail=1` reads from the end; explicit limit capped at {MAX_RESOURCE_LOG_BYTES} bytes)."
            ),
            "mimeType": "text/plain",
        }]
    })
}

/// Serve MCP `resources/read` for `skill://agyrs-shell/SKILL.md` and `agyrs-shell://logs/{id}[?query]`.
pub(crate) fn read_resource(execution: &ExecutionService, uri: &str) -> Result<Value, RpcError> {
    if uri == SKILL_RESOURCE_URI {
        return Ok(json!({
            "contents": [{
                "uri": SKILL_RESOURCE_URI,
                "mimeType": "text/markdown",
                "text": EMBEDDED_SKILL_MD,
            }]
        }));
    }

    if let Some(rest) = uri.strip_prefix(LOG_URI_PREFIX) {
        let (id_part, query_part) = match rest.split_once('?') {
            Some((id, q)) => (id, Some(q)),
            None => (rest, None),
        };
        if !is_valid_log_id(id_part) {
            return Err(RpcError::resource_not_found(format!(
                "Resource not found: {uri}"
            )));
        }
        let query = parse_log_query(query_part)?;
        let append_notice =
            !query.explicit_limit || query.limit > RESOURCE_LOG_NOTICE_RESERVE_BYTES;
        let res = if query.tail {
            execution.read_resource_log_tail(id_part, query.stream, query.limit, append_notice)
        } else {
            execution.read_resource_log_with_notice(
                id_part,
                query.stream,
                query.offset,
                query.limit,
                append_notice,
            )
        };
        let Some(res) = res else {
            return Err(RpcError::resource_not_found(format!(
                "Resource not found: {uri}"
            )));
        };
        return Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "text/plain",
                "text": res.text,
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
    use agyrs_core::mcp_proto::{JSONRPC_INVALID_PARAMS, JSONRPC_RESOURCE_NOT_FOUND};

    #[test]
    fn parses_valid_and_invalid_log_queries_and_validates_ids() {
        assert_eq!(parse_log_query(None).unwrap(), LogResourceQuery::default());
        assert_eq!(
            parse_log_query(None).unwrap().limit,
            default_resource_log_limit()
        );
        assert!(!parse_log_query(None).unwrap().explicit_limit);
        assert_eq!(
            parse_log_query(Some("stream=stdout&offset=12&limit=64")).unwrap(),
            LogResourceQuery {
                stream: StreamSelection::Stdout,
                offset: 12,
                limit: 64,
                explicit_limit: true,
                tail: false,
            }
        );
        assert_eq!(
            parse_log_query(Some("stream=stderr&tail=1&limit=512")).unwrap(),
            LogResourceQuery {
                stream: StreamSelection::Stderr,
                offset: 0,
                limit: 512,
                explicit_limit: true,
                tail: true,
            }
        );
        assert!(parse_log_query(Some("tail=true&offset=0")).unwrap().tail);
        assert!(!parse_log_query(Some("tail=false&offset=5")).unwrap().tail);
        assert!(!parse_log_query(Some("tail=0&offset=5")).unwrap().tail);
        // Oversized limit clamps to MAX_RESOURCE_LOG_BYTES.
        assert_eq!(
            parse_log_query(Some("limit=99999999")).unwrap().limit,
            MAX_RESOURCE_LOG_BYTES
        );

        for bad in [
            "limit=0",
            "limit=-5",
            "limit=abc",
            "offset=-1",
            "offset=xyz",
            "stream=invalid",
            "tail=yes",
            "tail=1&tail=0",
            "tail=1&offset=1",
            "tail=true&offset=10",
            "unknown=1",
            "stream=stdout&stream=stderr",
            "bare_key",
            "stream=stdout&&offset=0",
            "offset=0#frag",
        ] {
            let err = parse_log_query(Some(bad)).unwrap_err();
            assert_eq!(err.code, JSONRPC_INVALID_PARAMS, "bad={bad}, err={err:?}");
        }

        assert!(is_valid_log_id("log-abc123"));
        assert!(is_valid_log_id("job-1-abc"));
        for bad_id in ["", "..", "../secret", "a/b", r"a\b", "id#frag"] {
            assert!(!is_valid_log_id(bad_id), "bad_id={bad_id}");
        }

        // SHA-256 is 64 lowercase hex characters.
        assert_eq!(SKILL_SHA256.len(), 64);
        assert!(
            SKILL_SHA256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        // Ensure error code constant matches -32002.
        assert_eq!(JSONRPC_RESOURCE_NOT_FOUND, -32002);
    }
}
