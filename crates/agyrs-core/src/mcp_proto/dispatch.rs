//! MCP JSON-RPC 2.0 request/notification dispatch, protocol negotiation, and response emission.

use super::{
    ALL_SUPPORTED_PROTOCOL_VERSIONS, DEFAULT_CACHE_TTL_MS, DEFAULT_PROTOCOL_VERSION, InFlightEntry,
    McpHandler, PROTOCOL_VERSION_2026, PeerHandle, RequestContext, RequestIdKey, RpcError,
    SUPPORTED_PROTOCOL_VERSIONS,
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio_util::sync::CancellationToken;

pub const META_PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
pub const META_SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtocolEra {
    Legacy2025,
    Modern2026,
}

pub(super) fn response(id: Value, outcome: Result<Value, RpcError>) -> String {
    let message = match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(err) => json!({ "jsonrpc": "2.0", "id": id, "error": err.to_json_error() }),
    };
    message.to_string()
}

pub(super) fn handle_client_notification<H: McpHandler>(
    handler: &H,
    in_flight: &Mutex<HashMap<RequestIdKey, InFlightEntry>>,
    method: &str,
    params: Option<&Value>,
) {
    match method {
        super::WORKER_IPC_PAUSE => {
            if let Some(paused) = params
                .and_then(|p| p.get("paused"))
                .and_then(Value::as_bool)
            {
                handler.set_worker_ipc_paused(paused);
            }
        }
        "notifications/initialized" => {
            handler.on_initialized();
        }
        "notifications/roots/list_changed" => {
            handler.on_roots_list_changed();
        }
        "notifications/cancelled" => {
            if let Some(req_id) = params.and_then(|p| p.get("requestId"))
                && let Some(key) = RequestIdKey::from_value(req_id)
            {
                let token = {
                    let map = in_flight.lock();
                    map.get(&key).map(|e| e.token.clone())
                };
                if let Some(tok) = token {
                    tok.cancel();
                }
            }
        }
        _ => {}
    }
}

fn negotiate_protocol_version(requested: Option<&str>, allow_2026: bool) -> &'static str {
    let candidates: &[&str] = if allow_2026 {
        &ALL_SUPPORTED_PROTOCOL_VERSIONS
    } else {
        &SUPPORTED_PROTOCOL_VERSIONS
    };
    requested
        .and_then(|v| candidates.iter().copied().find(|&s| s == v))
        .unwrap_or(DEFAULT_PROTOCOL_VERSION)
}

fn check_optional_object_params(params: Option<&Value>, method: &str) -> Result<(), RpcError> {
    match params {
        None | Some(Value::Null) | Some(Value::Object(_)) => Ok(()),
        Some(_) => Err(RpcError::invalid_params(format!(
            "{method} params must be a JSON object."
        ))),
    }
}

fn resolve_request_era<H: McpHandler>(
    handler: &H,
    method: &str,
    params: Option<&Value>,
) -> Result<ProtocolEra, RpcError> {
    let meta_version = params
        .and_then(Value::as_object)
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object)
        .and_then(|m| m.get(META_PROTOCOL_VERSION_KEY));

    match meta_version {
        Some(Value::String(raw)) => {
            let ver = raw.trim();
            if ver == PROTOCOL_VERSION_2026 {
                Ok(ProtocolEra::Modern2026)
            } else if SUPPORTED_PROTOCOL_VERSIONS.contains(&ver) {
                Ok(ProtocolEra::Legacy2025)
            } else {
                Err(RpcError::unsupported_protocol_version(ver))
            }
        }
        Some(_) => Err(RpcError::invalid_params(
            "_meta['io.modelcontextprotocol/protocolVersion'] must be a string.",
        )),
        None => {
            if method == "server/discover" {
                Ok(ProtocolEra::Modern2026)
            } else if method == "initialize" {
                Ok(ProtocolEra::Legacy2025)
            } else if handler.is_modern_2026() {
                Ok(ProtocolEra::Modern2026)
            } else {
                Ok(ProtocolEra::Legacy2025)
            }
        }
    }
}

fn decorate_result(
    mut result: Value,
    era: ProtocolEra,
    cache: Option<(u64, &'static str)>,
) -> Value {
    if era == ProtocolEra::Modern2026
        && let Value::Object(ref mut map) = result
    {
        map.insert("resultType".to_string(), json!("complete"));
        if let Some((ttl_ms, scope)) = cache {
            map.insert("ttlMs".to_string(), json!(ttl_ms));
            map.insert("cacheScope".to_string(), json!(scope));
        }
    }
    result
}

pub(super) fn handle_drain_status<H: McpHandler>(
    handler: &H,
    id: Value,
    in_flight_requests: usize,
) -> Option<String> {
    let outcome = match handler.drain_status() {
        Some(mut status) => {
            if let Some(obj) = status.as_object_mut() {
                obj.entry("in_flight_requests")
                    .or_insert_with(|| json!(in_flight_requests));
            }
            Ok(status)
        }
        None => Err(RpcError::method_not_found("agyrs/drainStatus")),
    };
    Some(response(id, outcome))
}

fn parse_roots_array(
    obj: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<Vec<std::path::PathBuf>, RpcError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut roots = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) => roots.push(std::path::PathBuf::from(s)),
                    None => {
                        return Err(RpcError::invalid_params(format!(
                            "agyrs/restoreRoots params.{field} elements must be strings."
                        )));
                    }
                }
            }
            Ok(roots)
        }
        Some(_) => Err(RpcError::invalid_params(format!(
            "agyrs/restoreRoots params.{field} must be an array of strings."
        ))),
    }
}

fn handle_restore_roots<H: McpHandler>(
    handler: &H,
    params: Option<&Value>,
) -> Result<Value, RpcError> {
    let (workspace_roots, active_roots) = match params {
        None | Some(Value::Null) => (Vec::new(), Vec::new()),
        Some(Value::Object(obj)) => {
            let workspace = parse_roots_array(obj, "workspace_roots")?;
            let active = parse_roots_array(obj, "active_roots")?;
            let ambiguous = parse_roots_array(obj, "ambiguous_session_roots")?;
            let default_root = match obj.get("session_default_root") {
                None | Some(Value::Null) => None,
                Some(Value::String(root)) => Some(std::path::PathBuf::from(root)),
                Some(_) => {
                    return Err(RpcError::invalid_params(
                        "agyrs/restoreRoots params.session_default_root must be a string or null.",
                    ));
                }
            };
            let sessions = obj
                .get("checkpoint_sessions")
                .map(super::CheckpointSessions::deserialize)
                .transpose()
                .map_err(|err| {
                    RpcError::invalid_params(format!(
                        "agyrs/restoreRoots params.checkpoint_sessions: {err}"
                    ))
                })?
                .unwrap_or_default();
            if default_root.is_some() || !ambiguous.is_empty() || !sessions.is_empty() {
                handler.restore_worker_session(default_root, ambiguous, sessions)?;
            }
            (workspace, active)
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "agyrs/restoreRoots params must be a JSON object.",
            ));
        }
    };
    if handler.restore_worker_roots(workspace_roots, active_roots) {
        Ok(json!({ "ok": true }))
    } else {
        Err(RpcError::method_not_found("agyrs/restoreRoots"))
    }
}

pub(super) async fn handle_client_request<H: McpHandler>(
    peer: &PeerHandle,
    handler: &H,
    id: Value,
    method: &str,
    params: Option<Value>,
    cancel: CancellationToken,
    entered_at: std::time::Instant,
) -> Option<String> {
    let era = match resolve_request_era(handler, method, params.as_ref()) {
        Ok(era) => era,
        Err(err) => return Some(response(id, Err(err))),
    };

    if era == ProtocolEra::Modern2026
        && let Some(name) = params
            .as_ref()
            .and_then(|params| params.get("_meta"))
            .and_then(|meta| meta.get("io.modelcontextprotocol/clientInfo"))
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
    {
        handler.on_client_info(name);
    }
    let ctx = |progress_token| RequestContext {
        cancel: cancel.clone(),
        peer: peer.clone(),
        progress_token,
        modern_2026: era == ProtocolEra::Modern2026,
        entered_at,
    };
    let report_after_cancellation = method == "tools/call"
        && params
            .as_ref()
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|name| handler.report_cancelled_tool(name));
    let outcome: Result<Value, RpcError> = match method {
        "initialize" => handle_initialize(handler, params),
        "server/discover" => handle_server_discover(handler, params.as_ref()),
        "ping" => check_optional_object_params(params.as_ref(), "ping")
            .map(|()| decorate_result(json!({}), era, None)),
        "agyrs/drainStatus" => Err(RpcError::method_not_found("agyrs/drainStatus")),
        "agyrs/restoreRoots" => handle_restore_roots(handler, params.as_ref()),
        "tools/list" => {
            if let Err(err) = check_optional_object_params(params.as_ref(), "tools/list") {
                Err(err)
            } else if era == ProtocolEra::Legacy2025
                && let Some(raw_result) = handler.list_tools_raw_json()
            {
                let id_json = id.to_string();
                return Some(format!(
                    r#"{{"jsonrpc":"2.0","id":{id_json},"result":{raw_result}}}"#
                ));
            } else if era == ProtocolEra::Modern2026
                && let Some(raw_result) = handler.list_tools_raw_json_2026()
            {
                let id_json = id.to_string();
                return Some(format!(
                    r#"{{"jsonrpc":"2.0","id":{id_json},"result":{raw_result}}}"#
                ));
            } else if era == ProtocolEra::Modern2026
                && let Some(raw_result) = handler.list_tools_raw_json()
                && let Some(inner) = raw_result.strip_suffix('}')
                && raw_result.starts_with('{')
            {
                let id_json = id.to_string();
                return Some(format!(
                    r#"{{"jsonrpc":"2.0","id":{id_json},"result":{inner},"resultType":"complete","ttlMs":{DEFAULT_CACHE_TTL_MS},"cacheScope":"public"}}}}"#
                ));
            } else {
                Ok(decorate_result(
                    json!({ "tools": handler.list_tools() }),
                    era,
                    Some((DEFAULT_CACHE_TTL_MS, "public")),
                ))
            }
        }
        "prompts/list" => check_optional_object_params(params.as_ref(), "prompts/list").map(|()| {
            decorate_result(
                handler.list_prompts(),
                era,
                Some((DEFAULT_CACHE_TTL_MS, "public")),
            )
        }),
        "prompts/get" => match params.as_ref().and_then(Value::as_object) {
            Some(obj) => match obj.get("name").and_then(Value::as_str) {
                Some(name) if !name.is_empty() => handler
                    .get_prompt(name)
                    .map(|val| decorate_result(val, era, None)),
                _ => Err(RpcError::invalid_params(
                    "prompts/get requires a non-empty string params.name.",
                )),
            },
            None => Err(RpcError::invalid_params(
                "prompts/get requires an object params.",
            )),
        },
        "resources/list" => {
            check_optional_object_params(params.as_ref(), "resources/list").map(|()| {
                decorate_result(
                    handler.list_resources(),
                    era,
                    handler.list_resources_cache(),
                )
            })
        }
        "resources/templates/list" => {
            check_optional_object_params(params.as_ref(), "resources/templates/list").map(|()| {
                decorate_result(
                    handler.list_resource_templates(),
                    era,
                    Some((DEFAULT_CACHE_TTL_MS, "public")),
                )
            })
        }
        "resources/read" => match params.as_ref().and_then(Value::as_object) {
            Some(obj) => match obj.get("uri").and_then(Value::as_str) {
                Some(uri) if !uri.trim().is_empty() => {
                    let cache = if handler.is_public_resource(uri) {
                        Some((DEFAULT_CACHE_TTL_MS, "public"))
                    } else {
                        Some((0, "private"))
                    };
                    handler
                        .read_resource_async(uri, ctx(None))
                        .await
                        .map(|val| decorate_result(val, era, cache))
                }
                _ => Err(RpcError::invalid_params(
                    "resources/read requires a non-empty string params.uri.",
                )),
            },
            None => Err(RpcError::invalid_params(
                "resources/read requires an object params.",
            )),
        },
        "tools/call" => match parse_tool_call_params(params) {
            Ok((name, arguments, progress_token)) => {
                match handler.prepare_arguments(&name, arguments) {
                    Ok(arguments) => Ok(decorate_result(
                        handler
                            .call_tool(name, arguments, ctx(progress_token))
                            .await,
                        era,
                        None,
                    )),
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        },
        other => Err(RpcError::method_not_found(other)),
    };

    (!cancel.is_cancelled() || peer.is_closed() || report_after_cancellation)
        .then(|| response(id, outcome))
}

fn handle_server_discover<H: McpHandler>(
    handler: &H,
    params: Option<&Value>,
) -> Result<Value, RpcError> {
    check_optional_object_params(params, "server/discover")?;
    handler.on_protocol_era(true);
    handler.on_initialize(false, false);

    let mut result = json!({
        "resultType": "complete",
        "supportedVersions": [PROTOCOL_VERSION_2026],
        "capabilities": handler.discover_capabilities(),
        "_meta": {
            META_SERVER_INFO_KEY: {
                "name": handler.server_name(),
                "version": handler.server_version(),
            }
        },
        "ttlMs": DEFAULT_CACHE_TTL_MS,
        "cacheScope": "public",
    });
    if let Some(instructions) = handler.instructions()
        && let Value::Object(ref mut map) = result
    {
        map.insert("instructions".to_string(), json!(instructions));
    }
    Ok(result)
}

fn handle_initialize<H: McpHandler>(handler: &H, params: Option<Value>) -> Result<Value, RpcError> {
    let obj = match params.as_ref().and_then(Value::as_object) {
        Some(obj) => Some(obj),
        None if handler.require_initialize_object_params() => {
            return Err(RpcError::invalid_params(
                "initialize requires an object params.",
            ));
        }
        None => None,
    };
    let requested_version = match obj.and_then(|o| o.get("protocolVersion")) {
        Some(Value::String(s)) => Some(s.as_str().trim()),
        Some(_) if handler.require_initialize_object_params() => {
            return Err(RpcError::invalid_params(
                "initialize params.protocolVersion must be a string.",
            ));
        }
        Some(_) | None => None,
    };
    let roots_cap = obj
        .and_then(|o| o.get("capabilities"))
        .and_then(|c| c.get("roots"));
    let supports_roots = roots_cap.is_some_and(|v| !v.is_null() && *v != Value::Bool(false));
    let roots_list_changed = supports_roots
        && roots_cap
            .and_then(|v| v.get("listChanged"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

    let negotiated =
        negotiate_protocol_version(requested_version, handler.supports_2026_on_initialize());
    let modern = negotiated == PROTOCOL_VERSION_2026;
    if let Some(name) = obj
        .and_then(|params| params.get("clientInfo"))
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str)
    {
        handler.on_client_info(name);
    }
    handler.on_protocol_era(modern);
    handler.on_initialize(supports_roots && !modern, roots_list_changed && !modern);

    let mut result = json!({
        "protocolVersion": negotiated,
        "capabilities": handler.initialize_capabilities(),
        "serverInfo": {
            "name": handler.server_name(),
            "version": handler.server_version(),
        },
    });
    if let Some(instructions) = handler.instructions()
        && let Value::Object(ref mut map) = result
    {
        map.insert("instructions".to_string(), json!(instructions));
    }
    Ok(result)
}

fn parse_tool_call_params(
    params: Option<Value>,
) -> Result<(String, Value, Option<Value>), RpcError> {
    let Some(mut obj) = params.and_then(|v| match v {
        Value::Object(m) => Some(m),
        _ => None,
    }) else {
        return Err(RpcError::invalid_params(
            "tools/call requires an object params.",
        ));
    };

    let Some(name) = obj.remove("name").and_then(|v| match v {
        Value::String(s) if !s.is_empty() => Some(s),
        _ => None,
    }) else {
        return Err(RpcError::invalid_params(
            "tools/call requires a non-empty string params.name.",
        ));
    };

    let arguments = obj.remove("arguments").unwrap_or(Value::Null);

    let progress_token = obj
        .get("_meta")
        .and_then(|m| m.get("progressToken"))
        .cloned();

    Ok((name, arguments, progress_token))
}
