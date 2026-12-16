//! In-flight request lifetime, panic isolation and mixed single/batch response delivery.

use super::dispatch::{
    handle_client_notification, handle_client_request, handle_drain_status, response,
};
use super::framing::WireFormat;
use super::{
    InFlightEntry, InFlightGuard, McpHandler, PeerHandle, RequestContext, RequestIdKey, RpcError,
    route_client_response,
};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tokio::sync::mpsc;

enum InboundFrame {
    Request {
        id: Value,
        key: RequestIdKey,
        method: String,
        params: Option<Value>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
    Response(Map<String, Value>),
}

fn parse_item(value: Value) -> Result<InboundFrame, (Value, RpcError)> {
    let Value::Object(mut obj) = value else {
        return Err((
            Value::Null,
            RpcError::invalid_request("JSON-RPC message must be an object."),
        ));
    };
    if let Some(method_val) = obj.remove("method") {
        let Value::String(method) = method_val else {
            let id = obj.remove("id").unwrap_or(Value::Null);
            return Err((
                id,
                RpcError::invalid_request("JSON-RPC method must be a string."),
            ));
        };
        let params = obj.remove("params");
        if let Some(id) = obj.remove("id") {
            let key = RequestIdKey::from_value(&id).ok_or_else(|| {
                (
                    Value::Null,
                    RpcError::invalid_request("JSON-RPC id must be a string or number."),
                )
            })?;
            return Ok(InboundFrame::Request {
                id,
                key,
                method,
                params,
            });
        }
        return Ok(InboundFrame::Notification { method, params });
    }

    if obj.contains_key("id") && (obj.contains_key("result") || obj.contains_key("error")) {
        return Ok(InboundFrame::Response(obj));
    }

    let id = obj.remove("id").unwrap_or(Value::Null);
    Err((
        id,
        RpcError::invalid_request("Unrecognized JSON-RPC message."),
    ))
}

struct BatchReplies {
    parts: Vec<Option<String>>,
    remaining: usize,
}

enum Reply {
    Single(PeerHandle),
    Batch {
        peer: PeerHandle,
        state: Arc<Mutex<BatchReplies>>,
        index: usize,
    },
}

impl Reply {
    fn finish(self, message: Option<String>) {
        match self {
            Reply::Single(peer) => {
                if let Some(message) = message {
                    peer.enqueue_raw_frame(message);
                }
            }
            Reply::Batch { peer, state, index } => {
                let parts = {
                    let mut batch = state.lock();
                    batch.parts[index] = message;
                    batch.remaining -= 1;
                    if batch.remaining > 0 {
                        return;
                    }
                    std::mem::take(&mut batch.parts)
                };
                let body = parts.into_iter().flatten().collect::<Vec<_>>().join(",");
                if !body.is_empty() {
                    peer.enqueue_raw_frame(format!("[{body}]"));
                }
            }
        }
    }
}

/// Emits a JSON-RPC `-32603` internal error if the spawned handler unwinds, eliminating a nested
/// wrapper `tokio::spawn` on every async request.
struct PanicReplyGuard {
    reply: Option<Reply>,
    fallback_id: Option<Value>,
}

impl PanicReplyGuard {
    fn complete(mut self, message: Option<String>) {
        if let Some(reply) = self.reply.take() {
            reply.finish(message);
        }
    }
}

impl Drop for PanicReplyGuard {
    fn drop(&mut self) {
        if let Some(reply) = self.reply.take() {
            let id = self.fallback_id.take().unwrap_or(Value::Null);
            reply.finish(Some(response(
                id,
                Err(RpcError::new(
                    -32603,
                    "Internal error: tool execution panicked",
                )),
            )));
        }
    }
}

fn is_sync_inline_method(method: &str) -> bool {
    matches!(
        method,
        "ping"
            | "agyrs/drainStatus"
            | "agyrs/restoreRoots"
            | "tools/list"
            | "prompts/list"
            | "prompts/get"
            | "resources/list"
            | "resources/templates/list"
    )
}

pub(super) struct Requests<H> {
    peer: PeerHandle,
    handler: Arc<H>,
    in_flight: Arc<Mutex<HashMap<RequestIdKey, InFlightEntry>>>,
    active: mpsc::Sender<()>,
    seq: u64,
    first: bool,
}

impl<H: McpHandler> Requests<H> {
    pub(super) fn new(handler: Arc<H>, peer: PeerHandle, active: mpsc::Sender<()>) -> Self {
        Self {
            handler,
            peer,
            in_flight: Default::default(),
            active,
            seq: 0,
            first: true,
        }
    }

    pub(super) async fn receive(&mut self, bytes: &[u8], format: WireFormat) {
        let peer = self.peer.with_format(format);
        let first = std::mem::replace(&mut self.first, false);
        let bytes = if first {
            bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
        } else {
            bytes
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        match serde_json::from_slice(bytes) {
            Ok(Value::Array(items)) if items.is_empty() => {
                Reply::Single(peer).finish(Some(response(
                    Value::Null,
                    Err(RpcError::invalid_request("Empty batch.")),
                )));
            }
            Ok(Value::Array(items)) => {
                let count = items.len();
                let state = Arc::new(Mutex::new(BatchReplies {
                    parts: vec![None; count],
                    remaining: count,
                }));
                for (index, item) in items.into_iter().enumerate() {
                    let reply = Reply::Batch {
                        peer: peer.clone(),
                        state: Arc::clone(&state),
                        index,
                    };
                    self.dispatch(item, &peer, reply, format).await;
                }
            }
            Ok(item) => {
                self.dispatch(item, &peer, Reply::Single(peer.clone()), format)
                    .await
            }
            Err(err) => {
                Reply::Single(peer).finish(Some(response(
                    Value::Null,
                    Err(RpcError::parse_error(err.to_string())),
                )));
            }
        }
    }

    async fn dispatch(&mut self, item: Value, peer: &PeerHandle, reply: Reply, format: WireFormat) {
        match parse_item(item) {
            Err((id, err)) => reply.finish(Some(response(id, Err(err)))),
            Ok(InboundFrame::Notification { method, params }) => {
                handle_client_notification(
                    self.handler.as_ref(),
                    &self.in_flight,
                    &method,
                    params.as_ref(),
                );
                reply.finish(None);
            }
            Ok(InboundFrame::Response(obj)) => {
                route_client_response(&peer.pending_outbound, &obj);
                reply.finish(None);
            }
            Ok(InboundFrame::Request {
                id,
                key,
                method,
                params,
            }) => {
                let entered = Instant::now();
                let cancel = peer.shutdown.child_token();
                if method == "agyrs/drainStatus" {
                    let in_flight_count = self.in_flight.lock().len();
                    reply.finish(handle_drain_status(
                        self.handler.as_ref(),
                        id,
                        in_flight_count,
                    ));
                    return;
                }
                // Task scheduling order can differ from input order, including
                // between members of one JSON-RPC batch.
                let turn = if method == "tools/call" {
                    params.as_ref().and_then(|p| {
                        let name = p.get("name")?.as_str()?;
                        self.handler.reserve_tool_call(name, &p["arguments"])
                    })
                } else {
                    None
                };
                let ctx = RequestContext {
                    peer: peer.clone(),
                    entered_at: entered,
                    cancel: cancel.clone(),
                    progress_token: None,
                    modern_2026: false,
                    turn,
                };
                if matches!(method.as_str(), "initialize" | "server/discover")
                    || is_sync_inline_method(&method)
                {
                    if matches!(method.as_str(), "initialize" | "server/discover") {
                        peer.session_header_framing
                            .store(format == WireFormat::ContentLength, Ordering::Relaxed);
                    }
                    reply.finish(
                        handle_client_request(self.handler.as_ref(), id, &method, params, ctx)
                            .await,
                    );
                    return;
                }
                self.seq = self.seq.wrapping_add(1);
                let seq = self.seq;
                self.in_flight.lock().insert(
                    key.clone(),
                    InFlightEntry {
                        seq,
                        token: cancel.clone(),
                    },
                );
                let guard = InFlightGuard {
                    key,
                    seq,
                    map: Arc::clone(&self.in_flight),
                };
                let active = self.active.clone();
                let handler = Arc::clone(&self.handler);
                let fallback_id = id.clone();
                tokio::spawn(async move {
                    let _active = active;
                    let _guard = guard;
                    let panic_guard = PanicReplyGuard {
                        reply: Some(reply),
                        fallback_id: Some(fallback_id),
                    };
                    let message =
                        handle_client_request(handler.as_ref(), id, &method, params, ctx).await;
                    panic_guard.complete(message);
                });
            }
        }
    }
}
