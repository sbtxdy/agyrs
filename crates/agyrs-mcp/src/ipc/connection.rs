//! Per-connection IPC request authentication, bounded framing, cancellation, and dispatch.

use super::server::SessionRootsSync;
use super::{
    FrameReadError, IPC_PROTOCOL_VERSION, IPC_SERVER_READ_TIMEOUT_SECS, MAX_IPC_FRAME_BYTES,
    constant_time_eq, is_forwardable_tool, read_bounded_ndjson_line_buf, write_ndjson_value,
};
use crate::protocol::{
    CodeTools, IpcDispatchRejection, ToolCallOverrides, tool_needs_workspace_roots, tracks_source,
};
use agyrs_core::limits::MIN_INLINE_MAX_BYTES;
use agyrs_core::paths::{
    canonicalize_best_effort, detect_unsafe_fallback_cwd, normalize_abs_target,
};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::sync::watch;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

pub(crate) type SessionRegisteredCallback = Arc<dyn Fn(&[PathBuf], Option<&str>) + Send + Sync>;

const MAX_IPC_CALL_MAX_BYTES: usize = 1_048_576;
const MAX_IPC_CALL_TIMEOUT_SECS: u64 = 600;
const MAX_SESSION_ROOTS: usize = 32;

pub(super) fn fallback_error(msg: &str) -> Value {
    json!({
        "v": IPC_PROTOCOL_VERSION,
        "ok": false,
        "fallback": true,
        "error": msg,
    })
}

fn unavailable_tool(name: &str) -> Value {
    if crate::protocol::is_file_write_tool(name) {
        protocol_error(&format!("{name} is disabled on this host. [effects: none]"))
    } else {
        let mut error = fallback_error(&format!("Tool '{name}' is disabled on host server"));
        error["disabled_tool"] = json!(name);
        error
    }
}

fn protocol_error(msg: &str) -> Value {
    json!({
        "v": IPC_PROTOCOL_VERSION,
        "ok": false,
        "fallback": false,
        "error": msg,
    })
}

fn validate_version_and_token(obj: &Map<String, Value>, expected_token: &str) -> Result<(), Value> {
    let version = obj.get("v").and_then(Value::as_u64).unwrap_or(0);
    if version != u64::from(IPC_PROTOCOL_VERSION) {
        return Err(fallback_error("IPC protocol version mismatch"));
    }
    let Some(token) = obj.get("token").and_then(Value::as_str) else {
        return Err(fallback_error("IPC authentication failed: missing token"));
    };
    if !constant_time_eq(token, expected_token) {
        return Err(fallback_error("IPC authentication failed: invalid token"));
    }
    Ok(())
}

async fn read_frame_with_timeout<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Value>, Value> {
    let read_res = timeout(
        Duration::from_secs(IPC_SERVER_READ_TIMEOUT_SECS),
        read_bounded_ndjson_line_buf(reader, MAX_IPC_FRAME_BYTES),
    )
    .await;

    let line = match read_res {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) => return Ok(None),
        Ok(Err(FrameReadError::TooLarge)) => {
            return Err(protocol_error("IPC frame exceeds 4 MiB limit"));
        }
        Ok(Err(FrameReadError::InvalidUtf8)) => {
            return Err(protocol_error("IPC frame is not valid UTF-8"));
        }
        Ok(Err(FrameReadError::Io)) => return Ok(None),
        Err(_) => return Err(fallback_error("IPC request read timed out")),
    };

    serde_json::from_str::<Value>(&line)
        .map(Some)
        .map_err(|_| protocol_error("IPC frame is not valid JSON"))
}

async fn read_frame_or_shutdown<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    shutdown: &CancellationToken,
) -> Result<Option<Value>, Value> {
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Ok(None),
        res = read_frame_with_timeout(reader) => res,
    }
}

fn session_id_from_frame(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
}

async fn dispatch_call_frame(
    obj: &Map<String, Value>,
    server: &CodeTools,
    roots_rx: &watch::Receiver<Vec<PathBuf>>,
    authenticated: bool,
    expected_token: &str,
    cancel: CancellationToken,
) -> Value {
    if !authenticated && let Err(err_val) = validate_version_and_token(obj, expected_token) {
        return err_val;
    }

    let Some(tool_name) = obj.get("tool").and_then(Value::as_str) else {
        return protocol_error("IPC call missing string field 'tool'");
    };
    if !is_forwardable_tool(tool_name) {
        return fallback_error(&format!("Tool '{tool_name}' is not eligible for IPC"));
    }
    if !server.has_ipc_tool(tool_name) {
        return unavailable_tool(tool_name);
    }

    let args = match obj.get("arguments") {
        Some(Value::Object(map)) => map.clone(),
        _ => return protocol_error("IPC call requires object field 'arguments'"),
    };
    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let max_bytes = obj
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(MIN_INLINE_MAX_BYTES, MAX_IPC_CALL_MAX_BYTES));
    let timeout_secs = obj
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, MAX_IPC_CALL_TIMEOUT_SECS));
    let client_workspace_roots = if tool_needs_workspace_roots(tool_name, &args) {
        roots_rx.borrow().clone()
    } else {
        Vec::new()
    };

    let session_id = if tracks_source(tool_name, &args)
        && let Some(raw) = obj.get("coverage_session_id")
    {
        let Some(id) = session_id_from_frame(raw) else {
            return protocol_error("Invalid IPC coverage_session_id");
        };
        Some(id.to_owned())
    } else {
        None
    };
    let call = server.call_ipc(
        tool_name,
        args,
        cwd,
        ToolCallOverrides {
            mcp_response: false,
            inline_max_bytes: max_bytes,
            call_timeout_secs: timeout_secs,
            entered_at: Some(std::time::Instant::now()),
            client_workspace_roots,
            session_id,
            cancel: Some(cancel),
            ..Default::default()
        },
    );
    match super::broker::ipc_call(tool_name, call).await {
        Ok(out) => {
            let mut reply = json!({
                "v": IPC_PROTOCOL_VERSION,
                "ok": true,
                "is_error": out.is_error,
                "text": out.text,
            });
            if let Some(data) = out.structured_content {
                reply["structuredContent"] = data;
            }
            reply
        }
        Err(IpcDispatchRejection::ToolNotEnabled) => unavailable_tool(tool_name),
    }
}

async fn invalidate_paths_frame(
    frame: &Map<String, Value>,
    declared: Vec<PathBuf>,
    shutdown: &CancellationToken,
) -> Value {
    let Some(cwd) = frame
        .get("cwd")
        .and_then(Value::as_str)
        .map(Path::new)
        .filter(|p| p.is_absolute())
    else {
        return protocol_error("Expected absolute cwd");
    };
    let Some(raw) = frame
        .get("paths")
        .and_then(Value::as_array)
        .filter(|p| !p.is_empty())
    else {
        return protocol_error("Expected non-empty paths array");
    };
    let cwd = cwd.to_owned();
    let workspace = cwd.clone();
    let raw = raw.clone();
    let refresh = move || {
        let paths = super::extract_validated_invalidate_paths(&cwd, &raw)?;
        let engine = agyrs_core::workspace::WorkspaceEngine::global();
        if paths.iter().all(|path| path.is_dir()) {
            // Mark directory invalidation before ACK. The next indexed read owns the rescan.
            engine.notify_paths_mutated(&paths);
        } else {
            engine.invalidate_paths(&paths);
        }
        Ok(paths)
    };
    run_invalidation(
        shutdown,
        Duration::from_secs(3),
        refresh,
        move |paths| async move {
            let (local, shared) = tokio::join!(
                agyrs_lsp::LspManager::global().flush_paths_changed(&paths, &[]),
                super::broker::invalidate(&workspace, &declared, &paths, &[]),
            );
            local.map_err(|_| "LSP invalidation failed")?;
            shared
        },
    )
    .await
}

async fn run_invalidation<F>(
    shutdown: &CancellationToken,
    budget: Duration,
    refresh: impl FnOnce() -> Result<Vec<PathBuf>, &'static str> + Send + 'static,
    flush: impl FnOnce(Vec<PathBuf>) -> F + Send + 'static,
) -> Value
where
    F: Future<Output = Result<(), &'static str>> + Send + 'static,
{
    if shutdown.is_cancelled() {
        return protocol_error("Server shutting down");
    }
    let worker = tokio::task::spawn_blocking(refresh);
    let abort = worker.abort_handle();
    let mut invalidation = Box::pin(async move {
        let paths = worker.await.map_err(|_| "Cache refresh failed")??;
        flush(paths).await
    });
    tokio::select! {
        biased;
        () = shutdown.cancelled() => {
            abort.abort();
            protocol_error("Server shutting down")
        }
        result = timeout(budget, &mut invalidation) => match result {
            Ok(Ok(())) => json!({"v":IPC_PROTOCOL_VERSION,"ok":true}),
            Ok(Err(error)) => protocol_error(error),
            Err(_) => {
                // The deadline bounds the ACK. Resume the same future so a late cache refresh
                // still reaches the LSP and a partially delivered batch is never replayed.
                let shutdown = shutdown.clone();
                tokio::spawn(async move {
                    let _ = shutdown.run_until_cancelled(invalidation).await;
                });
                protocol_error("Cache or LSP invalidation timed out")
            }
        },
    }
}

fn warm_roots_blocking(roots: &[PathBuf]) {
    let engine = agyrs_core::workspace::WorkspaceEngine::global();
    for root in roots {
        engine.get_or_create_repo(root).sync_if_needed(true);
    }
}

fn register_session_frame(
    frame: &Map<String, Value>,
    server: &CodeTools,
    roots_sync: Option<&SessionRootsSync>,
    on_session_registered: Option<&SessionRegisteredCallback>,
) -> Value {
    let Some(raw_roots) = frame.get("workspace_roots").and_then(Value::as_array) else {
        return protocol_error("Expected workspace_roots array");
    };
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut seen_canons: Vec<PathBuf> = Vec::new();
    for item in raw_roots {
        let Some(path) = normalize_abs_target(Some(item)) else {
            continue;
        };
        if !path.is_dir() || detect_unsafe_fallback_cwd(&path, None).is_some() {
            continue;
        }
        let canon = canonicalize_best_effort(&path);
        if server.is_spill_dir(&canon) {
            continue;
        }
        let dup = seen_canons.iter().any(|existing| {
            existing
                .to_string_lossy()
                .eq_ignore_ascii_case(&canon.to_string_lossy())
        });
        if !dup {
            seen_canons.push(canon);
            roots.push(path);
            if roots.len() >= MAX_SESSION_ROOTS {
                break;
            }
        }
    }

    let ambiguous = frame.get("ambiguous_session") == Some(&Value::Bool(true));
    if roots.is_empty()
        || roots_sync.is_some_and(|sync| !sync.try_claim_or_match_roots(&roots, !ambiguous))
    {
        return json!({
            "v": IPC_PROTOCOL_VERSION,
            "ok": false,
            "reason": "session bound to another workspace",
        });
    }

    let conversation_id = frame.get("conversation_id").and_then(session_id_from_frame);
    let warm_index = frame
        .get("warm_index")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(cid) = conversation_id {
        for root in &roots {
            server.sessions().register_workspace_session(root, cid);
        }
    } else if ambiguous {
        for root in &roots {
            server.sessions().mark_ambiguous(root);
        }
    }
    server.seed_active_roots(&roots);
    if conversation_id.is_some() {
        server.sync_ipc_roots();
    }
    if let Some(cb) = on_session_registered {
        cb(&roots, conversation_id);
    }
    if warm_index {
        let warm_roots = roots;
        tokio::task::spawn_blocking(move || warm_roots_blocking(&warm_roots));
    }
    json!({ "v": IPC_PROTOCOL_VERSION, "ok": true, "session_bound": conversation_id.is_some() })
}

async fn run_dispatch_with_cancel<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    obj: &Map<String, Value>,
    server: &CodeTools,
    roots_rx: &watch::Receiver<Vec<PathBuf>>,
    authenticated: bool,
    expected_token: &str,
    shutdown: &CancellationToken,
) -> Value {
    let cancel = shutdown.child_token();
    let dispatch = dispatch_call_frame(
        obj,
        server,
        roots_rx,
        authenticated,
        expected_token,
        cancel.clone(),
    );
    tokio::pin!(dispatch);

    let mut probe = [0u8; 1];
    let mut watch_disconnect = true;
    loop {
        tokio::select! {
            biased;
            resp = &mut dispatch => return resp,
            read_res = reader.read(&mut probe), if watch_disconnect => {
                match read_res {
                    Ok(0) | Err(_) => {
                        cancel.cancel();
                        watch_disconnect = false;
                    }
                    Ok(_) => {}
                }
            }
        }
    }
}

/// Handles a single IPC client connection.
/// Supports both:
/// 1. Two-phase handshake (`{"v":1,"op":"hello","token":...,"tool":...}` -> ack -> `{"v":1,"op":"call",...}`),
///    used by CLI clients so connect+auth+availability check fits inside the 50 ms budget without
///    risking non-idempotent replay of `apply_edits`.
/// 2. Single-frame direct call (`{"v":1,"token":...,"tool":...,"arguments":...,"cwd":...}`),
///    for simple direct protocol callers and tests.
#[cfg(test)]
pub(crate) async fn handle_ipc_connection<S>(
    stream: S,
    server: Arc<CodeTools>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    token: Arc<str>,
    shutdown: CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handle_ipc_connection_with_session_hook(stream, server, None, roots_rx, token, shutdown, None)
        .await;
}

pub(crate) async fn handle_ipc_connection_with_session_hook<S>(
    stream: S,
    server: Arc<CodeTools>,
    roots_sync: Option<Arc<SessionRootsSync>>,
    roots_rx: watch::Receiver<Vec<PathBuf>>,
    token: Arc<str>,
    shutdown: CancellationToken,
    on_session_registered: Option<SessionRegisteredCallback>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    let first_val = match read_frame_or_shutdown(&mut reader, &shutdown).await {
        Ok(Some(v)) => v,
        Ok(None) => return,
        Err(err_val) => {
            let _ = write_ndjson_value(&mut write_half, &err_val).await;
            return;
        }
    };

    let Some(first_obj) = first_val.as_object() else {
        let _ =
            write_ndjson_value(&mut write_half, &protocol_error("IPC frame must be object")).await;
        return;
    };

    let op = first_obj.get("op").and_then(Value::as_str);
    if op == Some(super::INVALIDATE_PATHS_OP) {
        let response = match validate_version_and_token(first_obj, &token) {
            Err(err) => err,
            Ok(()) => {
                let declared = roots_rx.borrow().clone();
                invalidate_paths_frame(first_obj, declared, &shutdown).await
            }
        };
        let _ = write_ndjson_value(&mut write_half, &response).await;
        return;
    }
    if op == Some(super::REGISTER_SESSION_OP) {
        let response = match validate_version_and_token(first_obj, &token) {
            Err(err) => err,
            Ok(()) => register_session_frame(
                first_obj,
                &server,
                roots_sync.as_deref(),
                on_session_registered.as_ref(),
            ),
        };
        let _ = write_ndjson_value(&mut write_half, &response).await;
        return;
    }
    if op == Some("hello") {
        if let Err(err_val) = validate_version_and_token(first_obj, &token) {
            let _ = write_ndjson_value(&mut write_half, &err_val).await;
            return;
        }
        if let Some(client_profile) = first_obj
            .get("profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && client_profile != super::current_ipc_build_profile()
        {
            let _ = write_ndjson_value(
                &mut write_half,
                &fallback_error("IPC build profile mismatch"),
            )
            .await;
            return;
        }
        // Legacy v1 clients retry locally after *any* unsuccessful hello. A policy denial for a
        // write must reach the call response, where those clients honor fallback=false.
        let requested_tool = first_obj.get("tool").and_then(Value::as_str);
        if let Some(tool_name) = requested_tool
            && tool_name != "apply_edits"
            && (!is_forwardable_tool(tool_name) || !server.has_ipc_tool(tool_name))
        {
            let _ = write_ndjson_value(&mut write_half, &unavailable_tool(tool_name)).await;
            return;
        }
        let can_apply = match requested_tool {
            Some(tool) if crate::protocol::is_file_write_tool(tool) => server.has_tool(tool),
            _ => server.has_tool("apply_edits"),
        };
        if write_ndjson_value(
            &mut write_half,
            &json!({
                "v": IPC_PROTOCOL_VERSION, "ok": true,
                "can_apply": can_apply,
                "can_verify": server.command_execution_allowed(),
            }),
        )
        .await
        .is_err()
        {
            return;
        }

        let call_val = match read_frame_or_shutdown(&mut reader, &shutdown).await {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(err_val) => {
                let _ = write_ndjson_value(&mut write_half, &err_val).await;
                return;
            }
        };
        let Some(call_obj) = call_val.as_object() else {
            let _ = write_ndjson_value(&mut write_half, &protocol_error("IPC call must be object"))
                .await;
            return;
        };
        let resp = run_dispatch_with_cancel(
            &mut reader,
            call_obj,
            &server,
            &roots_rx,
            true,
            &token,
            &shutdown,
        )
        .await;
        let _ = write_ndjson_value(&mut write_half, &resp).await;
        return;
    }

    let resp = run_dispatch_with_cancel(
        &mut reader,
        first_obj,
        &server,
        &roots_rx,
        false,
        &token,
        &shutdown,
    )
    .await;
    let _ = write_ndjson_value(&mut write_half, &resp).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::RegisteredTool;
    use agyrs_core::ToolOutput;

    #[tokio::test]
    async fn invalidation_releases_handler_while_refresh_is_blocked() {
        for cancel in [true, false] {
            let shutdown = CancellationToken::new();
            let worker_shutdown = shutdown.clone();
            let (started, worker_started) = tokio::sync::oneshot::channel();
            let (release, gate) = std::sync::mpsc::channel();
            let (flushed, delivered) = tokio::sync::oneshot::channel();
            let budget = if cancel {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(200)
            };
            let call = tokio::spawn(async move {
                let refresh = move || {
                    let _ = started.send(());
                    let _ = gate.recv_timeout(Duration::from_secs(3));
                    Ok(vec![PathBuf::from("changed.rs")])
                };
                run_invalidation(&worker_shutdown, budget, refresh, move |paths| async move {
                    let _ = flushed.send(paths);
                    Ok(())
                })
                .await
            });
            worker_started.await.expect("refresh started");
            if cancel {
                shutdown.cancel();
            }
            let reply = timeout(Duration::from_secs(2), call).await;
            let _ = release.send(());
            let reply = reply
                .expect("blocked refresh must release the IPC handler")
                .expect("handler joined");
            let expected = if cancel {
                "Server shutting down"
            } else {
                "Cache or LSP invalidation timed out"
            };
            assert_eq!(reply, protocol_error(expected));
            let sent = timeout(Duration::from_secs(2), delivered)
                .await
                .expect("late refresh resolved");
            if cancel {
                assert!(sent.is_err(), "shutdown cancels delivery");
            } else {
                assert_eq!(sent.expect("late flush"), [PathBuf::from("changed.rs")]);
            }
        }
    }

    #[tokio::test]
    async fn invalidation_never_acknowledges_a_failed_flush() {
        let reply = run_invalidation(
            &CancellationToken::new(),
            Duration::from_secs(1),
            || Ok(vec![PathBuf::from("changed.rs")]),
            |_| async { Err("Broker invalidation unconfirmed") },
        )
        .await;
        assert_eq!(reply, protocol_error("Broker invalidation unconfirmed"));
    }

    #[tokio::test]
    async fn invalidation_timeout_resumes_an_in_progress_flush() {
        let shutdown = CancellationToken::new();
        let (started, flushing) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        let (finished, delivered) = tokio::sync::oneshot::channel();
        let call = run_invalidation(
            &shutdown,
            Duration::from_millis(100),
            || Ok(vec![PathBuf::from("first.rs"), PathBuf::from("second.rs")]),
            move |paths| async move {
                started.send(paths[0].clone()).expect("first notification");
                gate.await.expect("release flush");
                finished
                    .send(paths[1].clone())
                    .expect("second notification");
                Ok(())
            },
        );
        let reply = timeout(Duration::from_secs(3), call)
            .await
            .expect("bounded ACK");
        assert_eq!(reply, protocol_error("Cache or LSP invalidation timed out"));
        let first = timeout(Duration::from_secs(2), flushing)
            .await
            .expect("flush started")
            .expect("first notification");
        assert_eq!(first, PathBuf::from("first.rs"));
        release.send(()).expect("flush still active");
        let last = timeout(Duration::from_secs(2), delivered)
            .await
            .expect("flush completed")
            .expect("delivered");
        assert_eq!(last, PathBuf::from("second.rs"));
    }

    #[tokio::test]
    async fn oversized_open_frame_returns_protocol_error_without_fallback() {
        use tokio::io::{AsyncReadExt, BufReader};

        let (_writer, pending) = tokio::io::duplex(1);
        let bytes = tokio::io::repeat(b'x').take(MAX_IPC_FRAME_BYTES as u64 + 1);
        let mut reader = BufReader::new(bytes.chain(pending));
        let error = timeout(Duration::from_secs(2), read_frame_with_timeout(&mut reader))
            .await
            .expect("must reject before the connection timeout")
            .expect_err("oversized IPC frame");
        assert_eq!(error, protocol_error("IPC frame exceeds 4 MiB limit"));
    }
    #[tokio::test]
    async fn dispatch_call_frame_forwards_roots_for_lsp_tools_and_analyze_lsp_actions() {
        let (_tx, roots_rx) =
            watch::channel(vec![PathBuf::from("C:/ws-a"), PathBuf::from("C:/ws-b")]);
        let mk_tool = |name: &str| RegisteredTool {
            name: name.to_string(),
            definition: json!({ "name": name }),
            handler: Arc::new(|_args, _cwd, overrides| {
                Box::pin(async move {
                    assert!(overrides.session_id.is_none(), "unexpected coverage scope");
                    ToolOutput::ok(format!("roots={}", overrides.client_workspace_roots.len()))
                })
            }),
        };
        let tools = CodeTools::new(
            vec![
                mk_tool("analyze"),
                mk_tool("batch_search"),
                mk_tool("checkpoint"),
                mk_tool("apply_edits"),
            ],
            false,
        )
        .with_ipc_only_tools(vec![mk_tool("diagnostics"), mk_tool("semantic_refs")]);
        let cancel = CancellationToken::new();

        for (tool, args, expected) in [
            ("diagnostics", json!({}), "roots=2"),
            ("semantic_refs", json!({}), "roots=2"),
            ("analyze", json!({ "action": "diagnostics" }), "roots=2"),
            ("analyze", json!({ "action": "semantic_refs" }), "roots=2"),
            ("analyze", json!({ "action": "symbol_refs" }), "roots=0"),
            ("batch_search", json!({}), "roots=0"),
            ("checkpoint", json!({"action":"list"}), "roots=2"),
            ("apply_edits", json!({}), "roots=2"),
        ] {
            let frame = json!({
                "v": IPC_PROTOCOL_VERSION,
                "token": "tok",
                "tool": tool,
                "coverage_session_id": "unrelated-reader",
                "arguments": args
            });
            let reply = dispatch_call_frame(
                frame.as_object().expect("obj"),
                &tools,
                &roots_rx,
                true,
                "tok",
                cancel.clone(),
            )
            .await;
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(reply["text"], expected, "tool={tool} reply={reply}");
        }
    }
}
