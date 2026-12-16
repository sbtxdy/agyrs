//! JSON-RPC framing, bootstrap snapshot, ID remapping, and queue pruning for the supervisor proxy.

use super::worker::{WorkerIo, WorkerSpawner};
use crate::session_helpers::{CheckpointSessions, checkpoint_sessions_cover};
use agyrs_core::mcp_proto::{MAX_MCP_FRAME_BYTES, ReadFrame, RequestIdKey, WireFormat, read_frame};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};
use tokio::time::Duration;

const SWAP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RestoreRootsPayload {
    #[serde(default)]
    pub workspace_roots: Vec<String>,
    #[serde(default)]
    pub active_roots: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_default_root: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ambiguous_session_roots: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub checkpoint_sessions: CheckpointSessions,
}

impl RestoreRootsPayload {
    pub fn is_empty(&self) -> bool {
        self.workspace_roots.is_empty()
            && self.active_roots.is_empty()
            && self.session_default_root.is_none()
            && self.ambiguous_session_roots.is_empty()
            && self.checkpoint_sessions.is_empty()
    }
}

pub struct SwappedWorker {
    pub worker: WorkerIo,
    pub tools_digest: Option<ToolsDigest>,
}

#[derive(Clone)]
pub(super) struct CodexHandoff {
    pub(super) expected_sha256: String,
    pub(super) tree_sitter: Value,
}

pub(super) async fn handshake_and_probe_worker(
    spawner: Arc<dyn WorkerSpawner>,
    codex: Option<CodexHandoff>,
    init: Option<BootstrapInit>,
    initialized_sent: bool,
    restore_roots: Option<RestoreRootsPayload>,
) -> Result<SwappedWorker, String> {
    let mut worker = spawner
        .spawn_candidate(codex.as_ref().map(|target| target.expected_sha256.clone()))
        .await
        .map_err(|e| format!("failed to spawn replacement worker: {e}"))?;

    let fingerprint = worker
        .file_stamp
        .filter(|_| worker.sha256.is_none())
        .map(|stamp| tokio::task::spawn_blocking(move || spawner.sha256_at(stamp)));
    let probe_res = tokio::time::timeout(SWAP_HANDSHAKE_TIMEOUT, async {
        let tools_digest = match init {
            None => {
                let ping_req = json!({
                    "jsonrpc": "2.0",
                    "id": "__agyrs_sup_ping",
                    "method": "ping",
                    "params": {},
                });
                write_framed(&mut worker.stdin, WireFormat::Ndjson, ping_req.to_string())
                    .await
                    .map_err(|e| format!("worker ping write failed: {e}"))?;
                let _ = read_worker_rpc_reply(&mut worker.stdout, "__agyrs_sup_ping").await?;
                send_restore_roots(&mut worker.stdin, &mut worker.stdout, restore_roots).await?;
                None
            }
            Some(init) => {
                let method = match init.era {
                    ProtocolEra::Legacy2025 => "initialize",
                    ProtocolEra::Modern2026 => "server/discover",
                };
                let mut init_obj = json!({
                    "jsonrpc": "2.0",
                    "id": "__agyrs_sup_init",
                    "method": method,
                });
                if let Some(params) = init.params
                    && let Some(map) = init_obj.as_object_mut()
                {
                    map.insert("params".to_string(), params);
                }
                write_framed(&mut worker.stdin, WireFormat::Ndjson, init_obj.to_string())
                    .await
                    .map_err(|e| format!("worker {method} write failed: {e}"))?;
                let _ = read_worker_rpc_reply(&mut worker.stdout, "__agyrs_sup_init").await?;

                if init.era == ProtocolEra::Legacy2025 && initialized_sent {
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/initialized",
                    });
                    write_framed(&mut worker.stdin, WireFormat::Ndjson, notif.to_string())
                        .await
                        .map_err(|e| format!("worker initialized notification failed: {e}"))?;
                }

                send_restore_roots(&mut worker.stdin, &mut worker.stdout, restore_roots).await?;

                if let Some(handoff) = &codex {
                    // Grammar availability is a worker property, even when the
                    // host has disabled batch_search or all its descriptions.
                    let probe = json!({
                        "jsonrpc": "2.0", "id": "__agyrs_sup_grammars",
                        "method": "agyrs/drainStatus", "params": {}
                    });
                    write_framed(&mut worker.stdin, WireFormat::Ndjson, probe.to_string())
                        .await
                        .map_err(|e| format!("Codex grammar probe write failed: {e}"))?;
                    let status =
                        read_worker_rpc_reply(&mut worker.stdout, "__agyrs_sup_grammars").await?;
                    if status.get("tree_sitter") != Some(&handoff.tree_sitter) {
                        return Err(
                            "Codex Tree-sitter grammars are incompatible or unavailable".into()
                        );
                    }
                }

                let tools_req = json!({
                    "jsonrpc": "2.0",
                    "id": "__agyrs_sup_tools",
                    "method": "tools/list",
                    "params": {},
                });
                write_framed(&mut worker.stdin, WireFormat::Ndjson, tools_req.to_string())
                    .await
                    .map_err(|e| format!("worker tools/list write failed: {e}"))?;
                let tools_res =
                    read_worker_rpc_reply(&mut worker.stdout, "__agyrs_sup_tools").await?;
                compute_tools_digest(tools_res.get("tools"))
            }
        };
        if let Some(hash) = fingerprint {
            worker.sha256 = hash.await.ok().flatten();
        }
        Ok::<_, String>(tools_digest)
    })
    .await;

    let err = match probe_res {
        Ok(Ok(tools_digest)) => {
            return Ok(SwappedWorker {
                worker,
                tools_digest,
            });
        }
        Ok(Err(err)) => err,
        Err(_) => "replacement worker handshake timed out after 5s".to_string(),
    };
    drop(worker.stdin);
    let _ = tokio::time::timeout(Duration::from_secs(2), worker.shutdown).await;
    Err(err)
}

async fn send_restore_roots<W: AsyncWrite + Unpin, R: AsyncBufRead + Unpin>(
    stdin: &mut W,
    stdout: &mut R,
    restore_roots: Option<RestoreRootsPayload>,
) -> Result<(), String> {
    let Some(payload) = restore_roots else {
        return Ok(());
    };
    if payload.is_empty() {
        return Ok(());
    }
    let params = serde_json::to_value(&payload)
        .map_err(|e| format!("worker agyrs/restoreRoots encode failed: {e}"))?;
    let req = json!({
        "jsonrpc": "2.0",
        "id": "__agyrs_sup_restore_roots",
        "method": "agyrs/restoreRoots",
        "params": params,
    });
    write_framed(stdin, WireFormat::Ndjson, req.to_string())
        .await
        .map_err(|e| format!("worker agyrs/restoreRoots write failed: {e}"))?;
    match read_worker_rpc_raw(stdout, "__agyrs_sup_restore_roots").await? {
        Ok(result) if result.get("ok") == Some(&Value::Bool(true)) => {}
        Ok(_) => return Err("replacement worker did not confirm restoreRoots".into()),
        Err(err)
            if payload.checkpoint_sessions.is_empty()
                && payload.session_default_root.is_none()
                && payload.ambiguous_session_roots.is_empty()
                && err.get("code").and_then(Value::as_i64) == Some(-32601) =>
        {
            return Ok(());
        }
        Err(err) => return Err(format!("replacement worker restoreRoots error: {err}")),
    }
    if payload.checkpoint_sessions.is_empty() {
        return Ok(());
    }

    // Older workers can acknowledge roots while ignoring checkpoint_sessions. Read back
    // the actual registry before the supervisor replaces the still-serving worker.
    let probe_id = "__agyrs_sup_verify_sessions";
    let probe = json!({"jsonrpc": "2.0", "id": probe_id, "method": "agyrs/drainStatus"});
    write_framed(stdin, WireFormat::Ndjson, probe.to_string())
        .await
        .map_err(|err| format!("worker checkpoint_sessions probe failed: {err}"))?;
    let status = read_worker_rpc_reply(stdout, probe_id).await?;
    let actual: CheckpointSessions =
        serde::Deserialize::deserialize(&status["checkpoint_sessions"]).map_err(|err| {
            format!("replacement worker returned invalid checkpoint_sessions: {err}")
        })?;
    if !checkpoint_sessions_cover(&actual, &payload.checkpoint_sessions) {
        return Err("replacement worker did not restore all checkpoint_sessions".into());
    }
    Ok(())
}

async fn read_worker_rpc_reply<R: AsyncBufRead + Unpin>(
    stdout: &mut R,
    expected_id: &str,
) -> Result<Value, String> {
    match read_worker_rpc_raw(stdout, expected_id).await? {
        Ok(result) => Ok(result),
        Err(err) => Err(format!("replacement worker handshake error: {err}")),
    }
}

async fn read_worker_rpc_raw<R: AsyncBufRead + Unpin>(
    stdout: &mut R,
    expected_id: &str,
) -> Result<Result<Value, Value>, String> {
    let mut buf = Vec::with_capacity(4096);
    loop {
        buf.clear();
        match read_frame(stdout, &mut buf, MAX_MCP_FRAME_BYTES)
            .await
            .map_err(|e| format!("worker stdout read error: {e}"))?
        {
            ReadFrame::Eof => return Err("replacement worker exited during handshake".to_string()),
            ReadFrame::Invalid(_, err) => {
                return Err(format!(
                    "invalid frame from replacement worker: {}",
                    err.message
                ));
            }
            ReadFrame::Message(_) => {
                if buf.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let val: Value = serde_json::from_slice(&buf)
                    .map_err(|e| format!("invalid JSON from replacement worker: {e}"))?;
                let Some(obj) = val.as_object() else {
                    continue;
                };
                if obj.get("id").and_then(Value::as_str) != Some(expected_id) {
                    continue;
                }
                if let Some(err) = obj.get("error") {
                    return Ok(Err(err.clone()));
                }
                return Ok(Ok(obj.get("result").cloned().unwrap_or(Value::Null)));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolEra {
    Legacy2025,
    Modern2026,
}

#[derive(Debug, Clone)]
pub struct BootstrapInit {
    pub era: ProtocolEra,
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct BootstrapState {
    pub init_request: Option<BootstrapInit>,
    pub initialized_sent: bool,
    pub tools_digest: Option<ToolsDigest>,
}

#[derive(Debug, Clone)]
pub struct QueuedHostFrame {
    pub raw_json: String,
    pub req_keys: Vec<RequestIdKey>,
    pub init_keys: Vec<RequestIdKey>,
    pub tools_list_keys: Vec<RequestIdKey>,
    pub reply_on_cancel_keys: Vec<RequestIdKey>,
}

#[derive(Debug)]
pub struct HostDispatchPlan {
    pub immediate_to_active: Vec<String>,
    pub cancellations: Vec<(Option<RequestIdKey>, String)>,
    pub forward_or_queue: Option<QueuedHostFrame>,
    pub roots_list_changed: bool,
}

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

pub fn jsonrpc_error_frame(id: &Value, code: i64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
    .to_string()
}

pub fn request_id_to_value(key: &RequestIdKey) -> Value {
    match key {
        RequestIdKey::String(s) => Value::String(s.clone()),
        RequestIdKey::Signed(n) => json!(n),
        RequestIdKey::Unsigned(u) => json!(u),
        RequestIdKey::Raw(raw) => serde_json::from_str(raw).unwrap_or_else(|_| json!(raw)),
    }
}

pub async fn write_framed<W: AsyncWrite + Unpin>(
    writer: &mut W,
    format: WireFormat,
    json: String,
) -> std::io::Result<()> {
    let encoded = format.encode(json);
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await
}

#[derive(Default)]
struct HostItemAccum {
    req_keys: Vec<RequestIdKey>,
    init_keys: Vec<RequestIdKey>,
    tools_list_keys: Vec<RequestIdKey>,
    reply_on_cancel_keys: Vec<RequestIdKey>,
    roots_list_changed: bool,
}

impl HostItemAccum {
    fn into_queued_frame(self, raw_json: String) -> QueuedHostFrame {
        QueuedHostFrame {
            raw_json,
            req_keys: self.req_keys,
            init_keys: self.init_keys,
            tools_list_keys: self.tools_list_keys,
            reply_on_cancel_keys: self.reply_on_cancel_keys,
        }
    }
}

pub fn inspect_host_frame(
    raw_bytes: &[u8],
    is_first: bool,
    bootstrap: &mut BootstrapState,
    outbound_worker_reqs: &mut HashMap<String, (u64, Value)>,
    active_gen: u64,
) -> Option<HostDispatchPlan> {
    let clean = if is_first {
        raw_bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw_bytes)
    } else {
        raw_bytes
    };
    if clean.iter().all(u8::is_ascii_whitespace) {
        return None;
    }

    let raw_str = String::from_utf8_lossy(clean).trim().to_string();
    let Ok(parsed) = serde_json::from_slice::<Value>(clean) else {
        return Some(HostDispatchPlan {
            immediate_to_active: Vec::new(),
            cancellations: Vec::new(),
            forward_or_queue: Some(QueuedHostFrame {
                raw_json: raw_str,
                req_keys: Vec::new(),
                init_keys: Vec::new(),
                tools_list_keys: Vec::new(),
                reply_on_cancel_keys: Vec::new(),
            }),
            roots_list_changed: false,
        });
    };

    let mut plan = HostDispatchPlan {
        immediate_to_active: Vec::new(),
        cancellations: Vec::new(),
        forward_or_queue: None,
        roots_list_changed: false,
    };

    match parsed {
        Value::Array(items) => {
            if items.is_empty() {
                plan.forward_or_queue = Some(QueuedHostFrame {
                    raw_json: raw_str,
                    req_keys: Vec::new(),
                    init_keys: Vec::new(),
                    tools_list_keys: Vec::new(),
                    reply_on_cancel_keys: Vec::new(),
                });
                return Some(plan);
            }
            let mut queue_items = Vec::with_capacity(items.len());
            let mut accum = HostItemAccum::default();
            let mut rewrote = false;

            for item in items {
                match classify_host_item(
                    item,
                    bootstrap,
                    outbound_worker_reqs,
                    active_gen,
                    &mut accum,
                ) {
                    HostItemAction::ImmediateWorker(val) => {
                        rewrote = true;
                        plan.immediate_to_active.push(val.to_string());
                    }
                    HostItemAction::Cancel(cancel_key, val) => {
                        plan.cancellations.push((cancel_key, val.to_string()));
                        rewrote = true;
                    }
                    HostItemAction::DropStale => {
                        rewrote = true;
                    }
                    HostItemAction::Queue(val) => queue_items.push(val),
                }
            }
            plan.roots_list_changed = accum.roots_list_changed;
            if !queue_items.is_empty() {
                let raw_json = if rewrote {
                    Value::Array(queue_items).to_string()
                } else {
                    raw_str
                };
                plan.forward_or_queue = Some(accum.into_queued_frame(raw_json));
            }
        }
        single => {
            let mut accum = HostItemAccum::default();
            let res = classify_host_item(
                single,
                bootstrap,
                outbound_worker_reqs,
                active_gen,
                &mut accum,
            );
            plan.roots_list_changed = accum.roots_list_changed;
            match res {
                HostItemAction::ImmediateWorker(val) => {
                    plan.immediate_to_active.push(val.to_string());
                }
                HostItemAction::Cancel(cancel_key, val) => {
                    plan.cancellations.push((cancel_key, val.to_string()));
                }
                HostItemAction::DropStale => {}
                HostItemAction::Queue(_) => {
                    plan.forward_or_queue = Some(accum.into_queued_frame(raw_str));
                }
            }
        }
    }

    Some(plan)
}

enum HostItemAction {
    ImmediateWorker(Value),
    Cancel(Option<RequestIdKey>, Value),
    DropStale,
    Queue(Value),
}

fn classify_host_item(
    mut val: Value,
    bootstrap: &mut BootstrapState,
    outbound_worker_reqs: &mut HashMap<String, (u64, Value)>,
    active_gen: u64,
    accum: &mut HostItemAccum,
) -> HostItemAction {
    let Some(obj) = val.as_object_mut() else {
        return HostItemAction::Queue(val);
    };

    if !obj.contains_key("method")
        && (obj.contains_key("result") || obj.contains_key("error"))
        && let Some(remapped_id) = obj.get("id").and_then(Value::as_str).map(str::to_owned)
    {
        if let Some((req_gen, orig_id)) = outbound_worker_reqs.remove(&remapped_id) {
            if req_gen == active_gen {
                obj.insert("id".to_string(), orig_id);
                return HostItemAction::ImmediateWorker(val);
            }
            return HostItemAction::DropStale;
        }
        if remapped_id.starts_with("__agyrs_w") {
            return HostItemAction::DropStale;
        }
    }

    let Some(method) = obj.get("method").and_then(Value::as_str).map(str::to_owned) else {
        return HostItemAction::Queue(val);
    };

    if let Some(id_val) = obj.get("id") {
        if let Some(key) = RequestIdKey::from_value(id_val) {
            match method.as_str() {
                "initialize" => {
                    bootstrap.init_request = Some(BootstrapInit {
                        era: ProtocolEra::Legacy2025,
                        params: obj.get("params").cloned(),
                    });
                    bootstrap.initialized_sent = false;
                    accum.init_keys.push(key.clone());
                }
                "server/discover" => {
                    bootstrap.init_request = Some(BootstrapInit {
                        era: ProtocolEra::Modern2026,
                        params: obj.get("params").cloned(),
                    });
                    accum.init_keys.push(key.clone());
                }
                "tools/list" => {
                    accum.tools_list_keys.push(key.clone());
                }
                "tools/call" => {
                    if let Some(name) = obj
                        .get("params")
                        .and_then(|p| p.get("name"))
                        .and_then(Value::as_str)
                        && {
                            let bare = name.strip_prefix("agyrs_agyrs_").unwrap_or(name);
                            agyrs_mcp::protocol::is_file_write_tool(bare) || bare == "checkpoint"
                        }
                    {
                        accum.reply_on_cancel_keys.push(key.clone());
                    }
                }
                _ => {}
            }
            accum.req_keys.push(key);
        }
        return HostItemAction::Queue(val);
    }

    match method.as_str() {
        // Only the supervisor may change IPC admission. This includes batch notifications.
        agyrs_core::mcp_proto::WORKER_IPC_PAUSE => HostItemAction::DropStale,
        "notifications/initialized" => {
            bootstrap.initialized_sent = true;
            HostItemAction::Queue(val)
        }
        "notifications/cancelled" => {
            let cancel_key = obj
                .get("params")
                .and_then(|p| p.get("requestId"))
                .and_then(RequestIdKey::from_value);
            HostItemAction::Cancel(cancel_key, val)
        }
        "notifications/roots/list_changed" => {
            accum.roots_list_changed = true;
            HostItemAction::Queue(val)
        }
        _ => HostItemAction::Queue(val),
    }
}

/// Attempts to prune a queued request matching `target` before it is forwarded to a new worker.
/// Returns `true` if a queued request was matched and removed (so no `notifications/cancelled`
/// needs to reach the active worker).
pub fn prune_queued_request(queue: &mut VecDeque<QueuedHostFrame>, target: &RequestIdKey) -> bool {
    let mut removed = false;
    let mut idx = 0usize;
    while idx < queue.len() {
        if !queue[idx].req_keys.contains(target) {
            idx += 1;
            continue;
        }
        removed = true;
        let frame = &mut queue[idx];
        frame.req_keys.retain(|k| k != target);
        frame.init_keys.retain(|k| k != target);
        frame.tools_list_keys.retain(|k| k != target);
        frame.reply_on_cancel_keys.retain(|k| k != target);

        if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&frame.raw_json) {
            let kept: Vec<Value> = items
                .into_iter()
                .filter(|item| {
                    item.get("id").and_then(RequestIdKey::from_value).as_ref() != Some(target)
                })
                .collect();
            if kept.is_empty() {
                queue.remove(idx);
                continue;
            }
            frame.raw_json = Value::Array(kept).to_string();
            idx += 1;
        } else {
            queue.remove(idx);
        }
    }
    removed
}

pub fn ensure_list_changed_capability(obj: &mut Map<String, Value>) -> bool {
    let Some(result) = obj.get_mut("result").and_then(Value::as_object_mut) else {
        return false;
    };
    let caps = result
        .entry("capabilities".to_string())
        .or_insert_with(|| json!({}));
    if let Some(caps_obj) = caps.as_object_mut() {
        caps_obj.insert("tools".to_string(), json!({ "listChanged": true }));
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn restore_requires_checkpoint_ownership_even_if_worker_acknowledges_roots() {
        let payload = RestoreRootsPayload {
            checkpoint_sessions: [
                ("d:/repo".into(), ["alpha".into(), "beta".into()].into()),
                ("d:/repo/sub".into(), Default::default()),
            ]
            .into(),
            ..Default::default()
        };
        let ack = json!({"id":"__agyrs_sup_restore_roots", "result":{"ok":true}});
        for (status, accepted) in [
            (json!({}), false),
            (
                json!({"checkpoint_sessions":{"d:/repo":["alpha"], "d:/repo/sub":[]}}),
                false,
            ),
            (
                json!({"checkpoint_sessions":{"d:/repo":["alpha", "beta"]}}),
                false,
            ),
            (
                json!({"checkpoint_sessions":payload.checkpoint_sessions}),
                true,
            ),
            (
                json!({"checkpoint_sessions":{"d:/repo":["alpha", "beta"], "d:/repo/sub":["live"]}}),
                true,
            ),
        ] {
            let reply = json!({"id":"__agyrs_sup_verify_sessions", "result":status});
            let input = format!("{ack}\n{reply}\n");
            let mut output = Vec::new();
            let result =
                send_restore_roots(&mut output, &mut input.as_bytes(), Some(payload.clone())).await;
            assert_eq!(result.is_ok(), accepted, "{reply}: {result:?}");
            assert!(
                String::from_utf8(output)
                    .unwrap()
                    .contains("agyrs/drainStatus")
            );
        }
        let missing = json!({"id":"__agyrs_sup_restore_roots", "error":{"code":-32601}});
        let input = format!("{missing}\n");
        for state in [
            payload,
            RestoreRootsPayload {
                ambiguous_session_roots: vec!["d:/repo".into()],
                ..Default::default()
            },
        ] {
            assert!(
                send_restore_roots(&mut Vec::new(), &mut input.as_bytes(), Some(state))
                    .await
                    .is_err()
            );
        }
        let legacy = RestoreRootsPayload {
            workspace_roots: vec!["d:/repo".into()],
            ..Default::default()
        };
        send_restore_roots(&mut Vec::new(), &mut input.as_bytes(), Some(legacy))
            .await
            .unwrap();
    }

    #[test]
    fn only_supervisor_can_send_the_ipc_pause_notification() {
        let pause =
            json!({"method":agyrs_core::mcp_proto::WORKER_IPC_PAUSE, "params":{"paused":true}});
        let ping = json!({"method":"ping", "id":91});
        let batch = json!([pause, ping]);
        let plan = inspect_host_frame(
            batch.to_string().as_bytes(),
            false,
            &mut BootstrapState::default(),
            &mut HashMap::new(),
            1,
        )
        .unwrap();
        assert_eq!(
            plan.forward_or_queue.unwrap().raw_json,
            json!([ping]).to_string()
        );
        assert!(plan.immediate_to_active.is_empty());
    }

    #[test]
    fn restore_roots_payload_omits_empty_ambiguous_and_serializes_non_empty() {
        let empty = RestoreRootsPayload::default();
        assert!(empty.is_empty());

        let only_amb = RestoreRootsPayload {
            ambiguous_session_roots: vec!["d:/a".to_string(), "d:/b".to_string()],
            ..RestoreRootsPayload::default()
        };
        assert!(!only_amb.is_empty());
        let val = serde_json::to_value(&only_amb).expect("serialize");
        assert_eq!(
            val,
            json!({
                "workspace_roots": [],
                "active_roots": [],
                "ambiguous_session_roots": ["d:/a", "d:/b"],
            })
        );

        let non_amb = RestoreRootsPayload {
            workspace_roots: vec![],
            active_roots: vec!["d:/root-a".to_string()],
            session_default_root: None,
            ambiguous_session_roots: Vec::new(),
            checkpoint_sessions: Default::default(),
        };
        let val_non_amb = serde_json::to_value(&non_amb).expect("serialize");
        assert_eq!(
            val_non_amb,
            json!({
                "workspace_roots": [],
                "active_roots": ["d:/root-a"],
            })
        );
    }

    #[test]
    fn inspect_host_frame_marks_mutating_tools_including_rename_symbol_for_cancel_reply() {
        let mut bootstrap = BootstrapState::default();
        let mut outbound = HashMap::new();

        for (id, tool_name, expected_tracked) in [
            (1, "apply_edits", true),
            (2, "checkpoint", true),
            (3, "rename_symbol", true),
            (4, "agyrs_agyrs_rename_symbol", true),
            (5, "batch_search", false),
            (6, "read_slices", false),
        ] {
            let req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": tool_name, "arguments": {} }
            })
            .to_string();
            let plan = inspect_host_frame(req.as_bytes(), false, &mut bootstrap, &mut outbound, 1)
                .expect("plan");
            let queued = plan.forward_or_queue.expect("queued frame");
            let expected_key = RequestIdKey::Signed(id);
            assert_eq!(queued.req_keys, vec![expected_key.clone()]);
            if expected_tracked {
                assert_eq!(
                    queued.reply_on_cancel_keys,
                    vec![expected_key],
                    "expected {tool_name} to be tracked in reply_on_cancel_keys"
                );
            } else {
                assert!(
                    queued.reply_on_cancel_keys.is_empty(),
                    "did not expect {tool_name} in reply_on_cancel_keys"
                );
            }
        }

        // Batch containing rename_symbol + read-only tool tracks only rename_symbol and prunes cleanly.
        let batch = json!([
            {
                "jsonrpc": "2.0",
                "id": "ren-1",
                "method": "tools/call",
                "params": { "name": "rename_symbol", "arguments": {} }
            },
            {
                "jsonrpc": "2.0",
                "id": "ro-2",
                "method": "tools/call",
                "params": { "name": "batch_search", "arguments": {} }
            }
        ])
        .to_string();
        let plan = inspect_host_frame(batch.as_bytes(), false, &mut bootstrap, &mut outbound, 1)
            .expect("batch plan");
        let queued = plan.forward_or_queue.expect("batch queued");
        let ren_key = RequestIdKey::String("ren-1".to_string());
        assert_eq!(queued.reply_on_cancel_keys, vec![ren_key.clone()]);

        let mut queue = VecDeque::from([queued]);
        assert!(prune_queued_request(&mut queue, &ren_key));
        assert_eq!(queue.len(), 1);
        assert!(queue[0].reply_on_cancel_keys.is_empty());
    }

    proptest::proptest! {
        #[test]
        fn prop_batch_inspect_tracks_mutating_tools_and_prunes_cleanly(
            tools in proptest::collection::vec(
                proptest::sample::select(vec![
                    "apply_edits",
                    "rename_symbol",
                    "code_actions",
                    "checkpoint",
                    "batch_search",
                    "quick_outline",
                    "read_slices",
                    "analyze",
                ]),
                1..=8
            ),
            cancel_idx in 0usize..8usize,
        ) {
            let mut bootstrap = BootstrapState::default();
            let mut outbound = HashMap::new();
            let items: Vec<Value> = tools
                .iter()
                .enumerate()
                .map(|(idx, tool)| {
                    json!({
                        "jsonrpc": "2.0",
                        "id": format!("req-{idx}"),
                        "method": "tools/call",
                        "params": { "name": tool, "arguments": {} }
                    })
                })
                .collect();
            let batch_raw = Value::Array(items).to_string();
            let plan = inspect_host_frame(
                batch_raw.as_bytes(),
                false,
                &mut bootstrap,
                &mut outbound,
                1,
            )
            .expect("batch plan");
            let queued = plan.forward_or_queue.expect("queued frame");

            let expected_mutating: Vec<RequestIdKey> = tools
                .iter()
                .enumerate()
                .filter(|(_, t)| agyrs_mcp::protocol::is_file_write_tool(t) || **t == "checkpoint")
                .map(|(idx, _)| RequestIdKey::String(format!("req-{idx}")))
                .collect();
            proptest::prop_assert_eq!(&queued.reply_on_cancel_keys, &expected_mutating);
            proptest::prop_assert_eq!(queued.req_keys.len(), tools.len());

            let target_idx = cancel_idx % tools.len();
            let target_key = RequestIdKey::String(format!("req-{target_idx}"));
            let mut queue = VecDeque::from([queued]);
            proptest::prop_assert!(prune_queued_request(&mut queue, &target_key));
            if tools.len() == 1 {
                proptest::prop_assert!(queue.is_empty());
            } else {
                proptest::prop_assert_eq!(queue.len(), 1);
                let rem = &queue[0];
                proptest::prop_assert!(!rem.req_keys.contains(&target_key));
                proptest::prop_assert!(!rem.reply_on_cancel_keys.contains(&target_key));
                let parsed: Value = serde_json::from_str(&rem.raw_json).expect("valid remaining batch");
                let arr = parsed.as_array().expect("remaining array");
                proptest::prop_assert_eq!(arr.len(), tools.len() - 1);
                let target_absent = arr.iter().all(|v| {
                    v.get("id").and_then(RequestIdKey::from_value).as_ref() != Some(&target_key)
                });
                proptest::prop_assert!(target_absent);
            }
        }

        #[test]
        fn prop_restore_roots_payload_serde_roundtrip_and_is_empty(
            ws in proptest::collection::vec("[a-z0-9/:-]{1,16}", 0..=3),
            active in proptest::collection::vec("[a-z0-9/:-]{1,16}", 0..=3),
            default_root in proptest::option::of("[a-z0-9/:-]{1,16}"),
            ambiguous in proptest::collection::vec("[a-z0-9/:-]{1,16}", 0..=3),
        ) {
            let payload = RestoreRootsPayload {
                workspace_roots: ws,
                active_roots: active,
                session_default_root: default_root,
                ambiguous_session_roots: ambiguous,
                checkpoint_sessions: Default::default(),
            };
            let expected_empty = payload.workspace_roots.is_empty()
                && payload.active_roots.is_empty()
                && payload.session_default_root.is_none()
                && payload.ambiguous_session_roots.is_empty();
            proptest::prop_assert_eq!(payload.is_empty(), expected_empty);

            let wire = serde_json::to_string(&payload).expect("serialize RestoreRootsPayload");
            let decoded: RestoreRootsPayload =
                serde_json::from_str(&wire).expect("deserialize RestoreRootsPayload");
            proptest::prop_assert_eq!(decoded, payload);
        }
    }
}
