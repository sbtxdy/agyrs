//! Unit tests for supervisor blue-green reload, framing, reverse RPC, defer, rollback, and crash circuit breaker.

use super::control::{ControlCommand, ReloadRequest, StatusRequest};
use super::protocol::{compute_tools_digest, write_framed};
use super::run_proxy;
use super::worker::{FileStamp, WorkerIo, WorkerSpawner};
use agyrs_core::mcp_proto::{MAX_MCP_FRAME_BYTES, ReadFrame, WireFormat, read_frame};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

mod lifecycle;

type ScriptFn = Arc<
    dyn Fn(
            u32,
            tokio::io::ReadHalf<tokio::io::DuplexStream>,
            tokio::io::WriteHalf<tokio::io::DuplexStream>,
        ) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

type MockWorkerSpec = (u32, Option<String>, ScriptFn);

struct MockSpawner {
    scripts: Mutex<VecDeque<io::Result<MockWorkerSpec>>>,
    ipc_starts_paused: bool,
}

impl MockSpawner {
    fn new(items: Vec<io::Result<MockWorkerSpec>>) -> Self {
        Self {
            scripts: Mutex::new(VecDeque::from(items)),
            ipc_starts_paused: false,
        }
    }
}

impl WorkerSpawner for MockSpawner {
    fn spawn_worker(&self) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>> {
        let next = self
            .scripts
            .lock()
            .pop_front()
            .unwrap_or_else(|| Err(io::Error::other("no more mock workers")));
        Box::pin(async move {
            let (pid, sha256, script) = next?;
            let (sup_in, child_in) = tokio::io::duplex(64 * 1024);
            let (child_out, sup_out) = tokio::io::duplex(64 * 1024);
            let (in_read, _in_write) = tokio::io::split(child_in);
            let (_out_read, out_write) = tokio::io::split(child_out);
            let (_sup_in_read, sup_in_write) = tokio::io::split(sup_in);
            let (sup_out_read, _sup_out_write) = tokio::io::split(sup_out);
            let handle = tokio::spawn(script(pid, in_read, out_write));

            Ok(WorkerIo {
                stdin: Box::pin(sup_in_write),
                stdout: Box::pin(BufReader::new(sup_out_read)),
                pid,
                ipc_starts_paused: self.ipc_starts_paused,
                sha256,
                file_stamp: Some([1, u64::from(pid), 100]),
                shutdown: Box::pin(async move {
                    if let Err(err) = handle.await {
                        std::panic::resume_unwind(err.into_panic());
                    }
                }),
            })
        })
    }
}

fn scripted_worker(tools: Vec<Value>, active_jobs: Arc<AtomicU64>, mode: &'static str) -> ScriptFn {
    Arc::new(move |pid, read_half, mut write_half| {
        let tools = tools.clone();
        let active_jobs = Arc::clone(&active_jobs);
        Box::pin(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            let mut in_flight_reverse = false;
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if val.is_array() {
                    let items = val.as_array().cloned().unwrap_or_default();
                    let mut replies = Vec::new();
                    for item in items {
                        if let Some(id) = item.get("id").cloned() {
                            let method = item.get("method").and_then(Value::as_str).unwrap_or("");
                            let result = match method {
                                "ping" => json!({ "pid": pid }),
                                "tools/list" => json!({ "tools": tools }),
                                _ => json!({ "pid": pid, "method": method }),
                            };
                            replies.push(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
                        }
                    }
                    if !replies.is_empty() {
                        let _ = write_framed(
                            &mut write_half,
                            WireFormat::Ndjson,
                            Value::Array(replies).to_string(),
                        )
                        .await;
                    }
                    continue;
                }

                if !val.get("method").is_some()
                    && in_flight_reverse
                    && val.get("id") == Some(&json!(901))
                {
                    in_flight_reverse = false;
                    let roots = val.get("result").cloned().unwrap_or(Value::Null);
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": 10,
                        "result": { "pid": pid, "roots": roots },
                    });
                    let _ =
                        write_framed(&mut write_half, WireFormat::Ndjson, resp.to_string()).await;
                    continue;
                }

                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                let Some(id) = val.get("id").cloned() else {
                    continue;
                };

                if mode == "fail_init" && matches!(method, "initialize" | "server/discover") {
                    let err = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32603, "message": "broken init" }
                    });
                    let _ =
                        write_framed(&mut write_half, WireFormat::Ndjson, err.to_string()).await;
                    break;
                }

                if mode == "slow_fail_init" && matches!(method, "initialize" | "server/discover") {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    let err = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32603, "message": "broken init" }
                    });
                    let _ =
                        write_framed(&mut write_half, WireFormat::Ndjson, err.to_string()).await;
                    break;
                }

                if mode == "crash_on_call" && method == "tools/call" {
                    break;
                }

                if mode == "reverse_on_10" && method == "tools/call" && id == json!(10) {
                    in_flight_reverse = true;
                    let rev = json!({
                        "jsonrpc": "2.0",
                        "id": 901,
                        "method": "roots/list",
                    });
                    let _ =
                        write_framed(&mut write_half, WireFormat::Ndjson, rev.to_string()).await;
                    continue;
                }

                let reply = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": { "tools": { "listChanged": false } },
                            "serverInfo": { "name": "agyrs", "version": "3.0.0" }
                        }
                    }),
                    "server/discover" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "resultType": "complete",
                            "supportedVersions": ["2026-07-28"],
                            "capabilities": { "tools": { "listChanged": true } }
                        }
                    }),
                    "tools/list" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": tools }
                    }),
                    "agyrs/drainStatus" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "active_jobs": active_jobs.load(Ordering::SeqCst),
                            "running_foreground": 0,
                            "has_checkpoints": mode == "has_checkpoints",
                            "pid": pid,
                            "build_git_sha": "testsha",
                            "tree_sitter": {"profile": if mode == "slim" { "slim" } else { "full" }}
                        }
                    }),
                    "ping" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "pid": pid }
                    }),
                    "tools/call" => {
                        if mode == "slow_call" {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                        }
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "pid": pid, "name": val["params"]["name"] }
                        })
                    }
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "not found" }
                    }),
                };
                let _ = write_framed(&mut write_half, WireFormat::Ndjson, reply.to_string()).await;
                if mode == "exit_after_tools" && method == "tools/list" {
                    break;
                }
                if mode == "crash_after_drain" && method == "agyrs/drainStatus" {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    break;
                }
            }
        })
    })
}

async fn read_host_msg<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    expected_fmt: WireFormat,
) -> Value {
    let mut buf = Vec::new();
    match timeout(
        Duration::from_secs(3),
        read_frame(reader, &mut buf, MAX_MCP_FRAME_BYTES),
    )
    .await
    .expect("host read timeout")
    .expect("host read io")
    {
        ReadFrame::Message(fmt) => {
            assert_eq!(fmt, expected_fmt);
            serde_json::from_slice(&buf).expect("valid host json")
        }
        ReadFrame::Eof => panic!("unexpected EOF reading from supervisor"),
        ReadFrame::Invalid(_, e) => panic!("invalid frame from supervisor: {}", e.message),
    }
}

struct ProxyHost {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    commands: mpsc::Sender<ControlCommand>,
    task: tokio::task::JoinHandle<io::Result<()>>,
}

#[tokio::test]
async fn host_exit_drains_proxy_while_stdio_stays_open() {
    let script = scripted_worker(Vec::new(), Arc::new(AtomicU64::new(0)), "");
    let spawner = Arc::new(MockSpawner::new(vec![Ok((123, None, script))]));
    let initial = spawner.spawn_worker().await.expect("initial worker");
    let (mut host, supervisor) = tokio::io::duplex(32);
    let (reader, writer) = tokio::io::split(supervisor);
    let (_tx, rx) = mpsc::channel(8);
    let exit = CancellationToken::new();
    let task = tokio::spawn(run_proxy(
        BufReader::new(reader),
        writer,
        spawner,
        initial,
        None,
        rx,
        exit.clone(),
    ));
    host.write_all(b"Content-Length: x\r\n\r\n")
        .await
        .expect("send invalid frame");
    let mut first = [0u8; 1];
    tokio::time::timeout(
        Duration::from_secs(3),
        tokio::io::AsyncReadExt::read_exact(&mut host, &mut first),
    )
    .await
    .expect("reply started")
    .expect("first reply byte");
    exit.cancel();
    timeout(Duration::from_secs(3), task)
        .await
        .expect("proxy stopped")
        .expect("join")
        .expect("shutdown");
}

impl ProxyHost {
    async fn start(spawner: Arc<dyn WorkerSpawner>) -> Self {
        Self::with_buffer(spawner, 64 * 1024).await
    }

    async fn with_buffer(spawner: Arc<dyn WorkerSpawner>, bytes: usize) -> Self {
        let worker = spawner.spawn_worker().await.expect("initial worker");
        let (host, supervisor) = tokio::io::duplex(bytes);
        let (reader, writer) = tokio::io::split(host);
        let (input, output) = tokio::io::split(supervisor);
        let (commands, receiver) = mpsc::channel(8);
        let task = tokio::spawn(run_proxy(
            BufReader::new(input),
            output,
            spawner,
            worker,
            None,
            receiver,
            CancellationToken::new(),
        ));
        Self {
            reader: BufReader::new(reader),
            writer,
            commands,
            task,
        }
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.reader);
        timeout(Duration::from_secs(3), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn host_eof_defers_an_outstanding_drain_probe_immediately() {
    let probing = CancellationToken::new();
    let started = probing.clone();
    let script: ScriptFn = Arc::new(move |_, input, _output| {
        let started = started.clone();
        Box::pin(async move {
            let _keep_open = _output;
            let mut lines = BufReader::new(input).lines();
            let probe = lines.next_line().await.unwrap().unwrap();
            assert!(probe.contains("agyrs/drainStatus"));
            started.cancel();
            assert!(lines.next_line().await.unwrap().is_none());
        })
    });
    let mut host = ProxyHost::start(Arc::new(MockSpawner::new(vec![Ok((1, None, script))]))).await;
    let (reply, reload) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply,
        }))
        .await
        .unwrap();
    timeout(Duration::from_secs(3), probing.cancelled())
        .await
        .unwrap();
    host.writer.shutdown().await.unwrap();
    let result = timeout(Duration::from_secs(1), reload)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.status, "deferred");
    host.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn host_eof_starts_worker_rollback_and_keeps_the_final_reply() {
    let in_flight = CancellationToken::new();
    let started = in_flight.clone();
    let script: ScriptFn = Arc::new(move |_, input, mut output| {
        let started = started.clone();
        Box::pin(async move {
            let mut lines = BufReader::new(input).lines();
            let request = lines.next_line().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            started.cancel();
            let ping = lines.next_line().await.unwrap().unwrap();
            let ping: Value = serde_json::from_str(&ping).unwrap();
            assert_eq!(ping["method"], "ping");
            assert!(lines.next_line().await.unwrap().is_none(), "expected EOF");
            let pong = json!({"jsonrpc":"2.0", "id":ping["id"], "result":{}});
            write_framed(&mut output, WireFormat::Ndjson, pong.to_string())
                .await
                .unwrap();
            // Rollback starts at worker EOF and can take longer than a stalled write.
            tokio::time::sleep(Duration::from_millis(2200)).await;
            let reply = json!({"jsonrpc":"2.0", "id":request["id"], "result":{"rollback":"done"}});
            write_framed(&mut output, WireFormat::Ndjson, reply.to_string())
                .await
                .unwrap();
        })
    });
    let mut host = ProxyHost::start(Arc::new(MockSpawner::new(vec![Ok((1, None, script))]))).await;
    let edit = json!({
        "jsonrpc":"2.0", "id":7, "method":"tools/call",
        "params":{"name":"apply_edits", "arguments":{}}
    });
    write_framed(&mut host.writer, WireFormat::Ndjson, edit.to_string())
        .await
        .unwrap();
    timeout(Duration::from_secs(3), in_flight.cancelled())
        .await
        .unwrap();
    // Put a queued request behind the edit. Waiting for the normal reload drain
    // deadline would prevent this worker from starting rollback on EOF.
    let (reply, reload) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply,
        }))
        .await
        .unwrap();
    let (reply, status) = oneshot::channel();
    host.commands
        .send(ControlCommand::Status(StatusRequest { reply }))
        .await
        .unwrap();
    assert_eq!(status.await.unwrap().state, "draining");
    let ping = json!({"jsonrpc":"2.0", "id":8, "method":"ping"});
    write_framed(&mut host.writer, WireFormat::Ndjson, ping.to_string())
        .await
        .unwrap();
    host.writer.shutdown().await.unwrap();
    timeout(Duration::from_secs(6), &mut host.task)
        .await
        .expect("worker must see EOF before the proxy exits")
        .unwrap()
        .unwrap();
    assert_eq!(reload.await.unwrap().status, "deferred");
    let pong = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(pong["id"], 8);
    let reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(reply["id"], 7);
    assert_eq!(reply["result"]["rollback"], "done");
}

#[tokio::test]
async fn host_eof_limits_a_stalled_write_independently_of_rollback() {
    let script = scripted_worker(Vec::new(), Arc::new(AtomicU64::new(0)), "normal");
    let spawner = Arc::new(MockSpawner::new(vec![Ok((1, None, script))]));
    let initial = spawner.spawn_worker().await.unwrap();
    let input = b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n";
    let (_unread, output) = tokio::io::duplex(1);
    let (_tx, rx) = mpsc::channel(1);
    let proxy = run_proxy(
        &input[..],
        output,
        spawner,
        initial,
        None,
        rx,
        CancellationToken::new(),
    );
    let err = timeout(Duration::from_secs(4), proxy)
        .await
        .expect("a blocked host write must end before the request drain timeout")
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(err.to_string().contains("output drain"));
}

#[tokio::test]
async fn host_eof_during_swap_still_flushes_the_queue_after_old_worker_exits() {
    let exit_old = CancellationToken::new();
    let exit = exit_old.clone();
    let old: ScriptFn = Arc::new(move |_, input, mut output| {
        let exit = exit.clone();
        Box::pin(async move {
            let mut lines = BufReader::new(input).lines();
            let probe = lines.next_line().await.unwrap().unwrap();
            let probe: Value = serde_json::from_str(&probe).unwrap();
            assert_eq!(probe["method"], "agyrs/drainStatus");
            let reply = json!({"jsonrpc":"2.0", "id":probe["id"], "result":{"active_jobs":0}});
            write_framed(&mut output, WireFormat::Ndjson, reply.to_string())
                .await
                .unwrap();
            exit.cancelled().await;
        })
    });
    let swapping = CancellationToken::new();
    let started = swapping.clone();
    let old_exiting = exit_old.clone();
    let script = scripted_worker(Vec::new(), Arc::new(AtomicU64::new(0)), "normal");
    let new: ScriptFn = Arc::new(move |pid, input, output| {
        let exit = old_exiting.clone();
        let serve = script(pid, input, output);
        started.cancel();
        Box::pin(async move {
            exit.cancelled().await;
            // Keep the handshake outstanding while the old reader reports EOF.
            tokio::time::sleep(Duration::from_millis(50)).await;
            serve.await;
        })
    });
    let mut host = ProxyHost::start(Arc::new(MockSpawner::new(vec![
        Ok((1, None, old)),
        Ok((2, None, new)),
    ])))
    .await;
    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx,
        }))
        .await
        .unwrap();
    timeout(Duration::from_secs(3), swapping.cancelled())
        .await
        .unwrap();
    let (reply, followup) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply,
        }))
        .await
        .unwrap();
    let ping = json!({"jsonrpc":"2.0", "id":9, "method":"ping"});
    write_framed(&mut host.writer, WireFormat::Ndjson, ping.to_string())
        .await
        .unwrap();
    host.writer.shutdown().await.unwrap();
    timeout(Duration::from_secs(3), host.commands.closed())
        .await
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), followup)
            .await
            .unwrap()
            .unwrap()
            .status,
        "deferred"
    );
    exit_old.cancel();
    let reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(reply["id"], 9);
    assert_eq!(reply["result"]["pid"], 2);
    assert_eq!(rx.await.unwrap().status, "reloaded");
    host.close().await;
}

#[tokio::test]
async fn legacy_handshake_reload_and_tools_list_changed() {
    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            100,
            Some("sha1".into()),
            scripted_worker(vec![json!({"name": "tool_a"})], Arc::clone(&jobs), "normal"),
        )),
        Ok((
            200,
            Some("sha2".into()),
            scripted_worker(
                vec![json!({"name": "tool_a"}), json!({"name": "tool_b"})],
                Arc::clone(&jobs),
                "normal",
            ),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let init_reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(
        init_reply["result"]["capabilities"]["tools"]["listChanged"],
        true
    );

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
    )
    .await
    .unwrap();

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    let list_reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(list_reply["result"]["tools"].as_array().unwrap().len(), 1);

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "tool_a"}})
            .to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        100
    );

    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: Some("sha2".into()),
            force: false,
            reply: tx,
        }))
        .await
        .unwrap();
    let outcome = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert!(outcome.ok);
    assert_eq!(outcome.status, "reloaded");
    assert_eq!(outcome.old_worker_pid, 100);
    assert_eq!(outcome.new_worker_pid, Some(200));

    let notif = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(notif["method"], "notifications/tools/list_changed");

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "tool_b"}})
            .to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        200
    );

    host.close().await;
}

#[tokio::test]
async fn modern_2026_discover_and_content_length_batch_preserved() {
    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            101,
            Some("s1".into()),
            scripted_worker(vec![json!({"name": "t1"})], Arc::clone(&jobs), "normal"),
        )),
        Ok((
            202,
            Some("s2".into()),
            scripted_worker(vec![json!({"name": "t1"})], Arc::clone(&jobs), "normal"),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::ContentLength,
        json!({"jsonrpc": "2.0", "id": "d1", "method": "server/discover", "params": {}})
            .to_string(),
    )
    .await
    .unwrap();
    let disc = read_host_msg(&mut host.reader, WireFormat::ContentLength).await;
    assert_eq!(disc["result"]["supportedVersions"][0], "2026-07-28");

    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx,
        }))
        .await
        .unwrap();
    let outcome = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert_eq!(outcome.status, "reloaded");
    assert_eq!(outcome.new_worker_pid, Some(202));

    // Same tools digest -> no tools/list_changed notification emitted; next batch goes straight to W2.
    write_framed(
        &mut host.writer,
        WireFormat::ContentLength,
        json!([
            {"jsonrpc": "2.0", "id": "b1", "method": "ping", "params": {}},
            {"jsonrpc": "2.0", "id": "b2", "method": "tools/call", "params": {"name": "t1"}}
        ])
        .to_string(),
    )
    .await
    .unwrap();
    let batch = read_host_msg(&mut host.reader, WireFormat::ContentLength).await;
    let arr = batch.as_array().expect("batch array");
    assert_eq!(arr[0]["result"]["pid"], 202);
    assert_eq!(arr[1]["result"]["pid"], 202);

    host.close().await;
}

#[tokio::test]
async fn reverse_roots_list_and_queued_cancel_across_reload() {
    let jobs = Arc::new(AtomicU64::new(0));
    let w2_calls = Arc::new(AtomicUsize::new(0));
    let w2_calls_ref = Arc::clone(&w2_calls);
    let w2_script: ScriptFn = Arc::new(move |pid, read_half, mut write_half| {
        let w2_calls = Arc::clone(&w2_calls_ref);
        Box::pin(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let val: Value = serde_json::from_str(line.trim()).unwrap();
                let method = val["method"].as_str().unwrap_or("");
                if method == "tools/call" {
                    w2_calls.fetch_add(1, Ordering::SeqCst);
                }
                if let Some(id) = val.get("id").cloned() {
                    let result = match method {
                        "initialize" => {
                            json!({"protocolVersion": "2025-11-25", "capabilities": {"tools": {"listChanged": true}}})
                        }
                        "tools/list" => json!({"tools": [{"name": "tool_a"}]}),
                        _ => json!({"pid": pid}),
                    };
                    let _ = write_framed(
                        &mut write_half,
                        WireFormat::Ndjson,
                        json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
                    )
                    .await;
                }
            }
        })
    });

    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            10,
            Some("s1".into()),
            scripted_worker(
                vec![json!({"name": "tool_a"})],
                Arc::clone(&jobs),
                "reverse_on_10",
            ),
        )),
        Ok((20, Some("s2".into()), w2_script)),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {"roots": {}}}}).to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    // Start in-flight request 10 which triggers reverse roots/list from W1.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "tool_a"}})
            .to_string(),
    )
    .await
    .unwrap();
    let rev_req = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(rev_req["method"], "roots/list");
    let remapped_id = rev_req["id"].as_str().unwrap().to_string();
    assert!(remapped_id.starts_with("__agyrs_w1_"));

    // Start reload while id 10 is waiting on reverse roots/list -> supervisor enters Draining.
    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx,
        }))
        .await
        .unwrap();
    let (stx, srx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Status(StatusRequest { reply: stx }))
        .await
        .unwrap();
    let st = timeout(Duration::from_secs(3), srx).await.unwrap().unwrap();
    assert_eq!(st.state, "draining");

    // Queue id 12 while draining, then immediately cancel id 12 while queued.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": {"name": "tool_a"}})
            .to_string(),
    )
    .await
    .unwrap();
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 12}})
            .to_string(),
    )
    .await
    .unwrap();

    // Now answer W1's reverse roots/list -> Draining completes -> swap to W2 happens!
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": remapped_id, "result": {"roots": [{"uri": "file:///d:/proj"}]}})
            .to_string(),
    )
    .await
    .unwrap();

    let call10_reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(call10_reply["id"], 10);
    assert_eq!(call10_reply["result"]["pid"], 10);

    let outcome = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert_eq!(outcome.status, "reloaded");
    assert_eq!(outcome.new_worker_pid, Some(20));

    // Confirm queued+cancelled id 12 never reached W2.
    assert_eq!(w2_calls.load(Ordering::SeqCst), 0);

    host.close().await;
}

#[tokio::test]
async fn busy_defer_blocks_until_idle_then_auto_swaps() {
    let jobs = Arc::new(AtomicU64::new(1));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            110,
            Some("s1".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
        Ok((
            220,
            Some("s2".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx,
        }))
        .await
        .unwrap();
    let defer = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert!(defer.ok);
    assert_eq!(defer.status, "deferred");
    assert_eq!(defer.active_jobs, 1);

    // W1 is still serving while job is active.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        110
    );

    // Job ends; next completing request or 2s tick triggers automatic swap to W2.
    jobs.store(0, Ordering::SeqCst);
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        110
    );

    // Poll ping until auto-swap finishes (within ~200ms).
    let mut swapped_to_w2 = false;
    for seq in 3..20 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        write_framed(
            &mut host.writer,
            WireFormat::Ndjson,
            json!({"jsonrpc": "2.0", "id": seq, "method": "ping", "params": {}}).to_string(),
        )
        .await
        .unwrap();
        let reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
        if reply["result"]["pid"] == 220 {
            swapped_to_w2 = true;
            break;
        }
    }
    assert!(
        swapped_to_w2,
        "deferred reload must auto-swap once active_jobs drops to 0"
    );

    host.close().await;
}

#[tokio::test]
async fn blue_green_rollback_keeps_w1_alive_on_broken_w2() {
    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            310,
            Some("s1".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
        Ok((
            320,
            Some("bad".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "fail_init"),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx,
        }))
        .await
        .unwrap();
    let outcome = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert!(!outcome.ok);
    assert_eq!(outcome.status, "failed");

    // W1 must still respond normally after rollback.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        310
    );

    host.close().await;
}

#[tokio::test]
async fn crash_self_heals_once_and_trips_after_three_crashes() {
    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            401,
            Some("s1".into()),
            scripted_worker(
                vec![json!({"name": "a"})],
                Arc::clone(&jobs),
                "crash_on_call",
            ),
        )),
        Ok((
            402,
            Some("s2".into()),
            scripted_worker(
                vec![json!({"name": "a"})],
                Arc::clone(&jobs),
                "crash_on_call",
            ),
        )),
        Ok((
            403,
            Some("s3".into()),
            scripted_worker(
                vec![json!({"name": "a"})],
                Arc::clone(&jobs),
                "crash_on_call",
            ),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    // Crash 1 -> Host receives -32603 error, supervisor respawns worker 402.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 77, "method": "tools/call", "params": {"name": "a"}})
            .to_string(),
    )
    .await
    .unwrap();
    let err1 = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(err1["id"], 77);
    assert_eq!(err1["error"]["code"], -32603);

    // Ping succeeds on recovered worker 402!
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 78, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        402
    );

    // Crash 2 -> respawns worker 403.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 79, "method": "tools/call", "params": {"name": "a"}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    // Crash 3 -> trips circuit breaker and aborts supervisor with Err.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 80, "method": "tools/call", "params": {"name": "a"}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    let res = timeout(Duration::from_secs(3), host.task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        res.is_err(),
        "3 crashes within 10s must trip circuit breaker"
    );
}

#[test]
fn tools_digest_ignores_unchanged_and_detects_change() {
    let d1 = compute_tools_digest(Some(&json!([{"name": "a"}, {"name": "b"}])));
    let d2 = compute_tools_digest(Some(&json!([{"name": "a"}, {"name": "b"}])));
    let d3 = compute_tools_digest(Some(&json!([{"name": "a"}])));
    assert_eq!(d1, d2);
    assert_ne!(d1, d3);
}

#[tokio::test]
async fn checkpoints_reset_reflects_drain_status() {
    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            501,
            Some("s1".into()),
            scripted_worker(
                vec![json!({"name": "a"})],
                Arc::clone(&jobs),
                "has_checkpoints",
            ),
        )),
        Ok((
            502,
            Some("s2".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
        Ok((
            503,
            Some("s3".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx,
        }))
        .await
        .unwrap();
    let out = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert_eq!(out.status, "reloaded");
    assert!(
        out.checkpoints_reset,
        "checkpoints_reset should mirror has_checkpoints=true"
    );

    let (tx2, rx2) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx2,
        }))
        .await
        .unwrap();
    let out2 = timeout(Duration::from_secs(3), rx2).await.unwrap().unwrap();
    assert_eq!(out2.status, "reloaded");
    assert!(
        !out2.checkpoints_reset,
        "checkpoints_reset should be false when has_checkpoints=false"
    );

    host.close().await;
}

#[tokio::test]
async fn active_worker_exit_during_failed_swap_recovers_to_fresh_worker() {
    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            601,
            Some("s1".into()),
            scripted_worker(
                vec![json!({"name": "a"})],
                Arc::clone(&jobs),
                "crash_after_drain",
            ),
        )),
        Ok((
            602,
            Some("s2".into()),
            scripted_worker(
                vec![json!({"name": "a"})],
                Arc::clone(&jobs),
                "slow_fail_init",
            ),
        )),
        Ok((
            603,
            Some("s3".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx,
        }))
        .await
        .unwrap();
    let out = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert_eq!(out.status, "failed");

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    let ping_res = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(ping_res["result"]["pid"], 603);

    host.close().await;
}

#[tokio::test]
async fn split_content_length_frame_survives_interleaved_control_commands() {
    use tokio::io::AsyncWriteExt;

    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![Ok((
        701,
        Some("s1".into()),
        scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
    ))]));
    let mut host = ProxyHost::start(spawner).await;

    let init_body =
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string();
    let header = format!("Content-Length: {}\r\n\r\n", init_body.len());
    host.writer.write_all(header.as_bytes()).await.unwrap();
    host.writer.flush().await.unwrap();

    // Force select! to take ControlCommand::Status while Content-Length body is still pending.
    let (stx, srx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Status(StatusRequest { reply: stx }))
        .await
        .unwrap();
    let status = timeout(Duration::from_secs(3), srx).await.unwrap().unwrap();
    assert_eq!(status.worker_pid, 701);

    host.writer.write_all(init_body.as_bytes()).await.unwrap();
    host.writer.flush().await.unwrap();

    let init_reply = read_host_msg(&mut host.reader, WireFormat::ContentLength).await;
    assert_eq!(init_reply["id"], 1);
    assert_eq!(
        init_reply["result"]["capabilities"]["tools"]["listChanged"],
        true
    );

    host.close().await;
}

#[tokio::test]
async fn cancelled_non_reporting_request_unblocks_hot_reload() {
    let worker_in_flight = Arc::new(AtomicU64::new(0));
    let call_started = Arc::new(tokio::sync::Notify::new());
    let cancel_seen = Arc::new(tokio::sync::Notify::new());
    let release_worker = Arc::new(tokio::sync::Notify::new());

    let worker_in_flight_w1 = Arc::clone(&worker_in_flight);
    let call_started_w1 = Arc::clone(&call_started);
    let cancel_seen_w1 = Arc::clone(&cancel_seen);
    let release_worker_w1 = Arc::clone(&release_worker);
    let w1_script: ScriptFn = Arc::new(move |pid, read_half, mut write_half| {
        let in_flight = Arc::clone(&worker_in_flight_w1);
        let started = Arc::clone(&call_started_w1);
        let cancelled = Arc::clone(&cancel_seen_w1);
        let release = Arc::clone(&release_worker_w1);
        Box::pin(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "notifications/cancelled" {
                    // Simulate non-apply_edits tool suppression (dispatch.rs:283): no JSON-RPC response sent.
                    cancelled.notify_one();
                    continue;
                }
                let Some(id) = val.get("id").cloned() else {
                    continue;
                };
                match method {
                    "initialize" => {
                        let _ = write_framed(
                            &mut write_half,
                            WireFormat::Ndjson,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2025-11-25",
                                    "capabilities": { "tools": { "listChanged": false } },
                                    "serverInfo": { "name": "agyrs", "version": "3.0.0" }
                                }
                            })
                            .to_string(),
                        )
                        .await;
                    }
                    "tools/list" => {
                        let _ = write_framed(
                            &mut write_half,
                            WireFormat::Ndjson,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "tools": [{"name": "a"}] }
                            })
                            .to_string(),
                        )
                        .await;
                    }
                    "tools/call" => {
                        in_flight.store(1, Ordering::SeqCst);
                        started.notify_one();
                        let in_flight_bg = Arc::clone(&in_flight);
                        let release_bg = Arc::clone(&release);
                        tokio::spawn(async move {
                            release_bg.notified().await;
                            in_flight_bg.store(0, Ordering::SeqCst);
                        });
                    }
                    "agyrs/drainStatus" => {
                        let _ = write_framed(
                            &mut write_half,
                            WireFormat::Ndjson,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "active_jobs": 0,
                                    "running_foreground": 0,
                                    "in_flight_requests": in_flight.load(Ordering::SeqCst),
                                    "has_checkpoints": false,
                                    "pid": pid
                                }
                            })
                            .to_string(),
                        )
                        .await;
                    }
                    "ping" => {
                        let _ = write_framed(
                            &mut write_half,
                            WireFormat::Ndjson,
                            json!({"jsonrpc": "2.0", "id": id, "result": { "pid": pid }})
                                .to_string(),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        })
    });

    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((801, Some("s1".into()), w1_script)),
        Ok((
            802,
            Some("s2".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 50, "method": "tools/call", "params": {"name": "batch_search", "arguments": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(3), call_started.notified())
        .await
        .unwrap();

    // Cancel id=50: worker sends NO reply for id=50.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 50}})
            .to_string(),
    )
    .await
    .unwrap();

    // Wait until supervisor has forwarded notifications/cancelled to W1.
    timeout(Duration::from_secs(3), cancel_seen.notified())
        .await
        .unwrap();

    // Synchronize via Status barrier and verify supervisor cleared in_flight_client_reqs.
    let (stx, srx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Status(StatusRequest { reply: stx }))
        .await
        .unwrap();
    let st = timeout(Duration::from_secs(3), srx).await.unwrap().unwrap();
    assert_eq!(
        st.running_foreground,
        Some(0),
        "cancelled request must be cleared from supervisor in_flight_client_reqs"
    );

    // While worker's in_flight_requests is still 1, drainStatus must defer cleanly (not hang 10s).
    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: false,
            reply: tx,
        }))
        .await
        .unwrap();
    let deferred = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert_eq!(deferred.status, "deferred");
    assert_eq!(deferred.running_foreground, 1);

    // Worker finishes cancelling and drops in_flight_requests to 0 -> subsequent reload swaps cleanly.
    release_worker.notify_one();
    tokio::task::yield_now().await;
    let (tx2, rx2) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: false,
            reply: tx2,
        }))
        .await
        .unwrap();
    let reloaded = timeout(Duration::from_secs(3), rx2).await.unwrap().unwrap();
    assert!(reloaded.ok);
    assert_eq!(reloaded.status, "reloaded");
    assert_eq!(reloaded.new_worker_pid, Some(802));

    host.close().await;
}

#[tokio::test]
async fn leading_blank_line_before_content_length_preserves_framing() {
    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![Ok((
        805,
        Some("s1".into()),
        scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
    ))]));
    let mut host = ProxyHost::start(spawner).await;

    // Leading blank line must NOT lock host_format to Ndjson.
    host.writer.write_all(b"\r\n").await.unwrap();
    host.writer.flush().await.unwrap();
    write_framed(
        &mut host.writer,
        WireFormat::ContentLength,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();

    let mut buf = Vec::new();
    let frame = timeout(
        Duration::from_secs(3),
        read_frame(&mut host.reader, &mut buf, MAX_MCP_FRAME_BYTES),
    )
    .await
    .unwrap()
    .unwrap();
    let ReadFrame::Message(fmt) = frame else {
        panic!("expected Content-Length message after leading blank line");
    };
    assert_eq!(fmt, WireFormat::ContentLength);
    let reply: Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(
        reply["result"]["capabilities"]["tools"]["listChanged"],
        true
    );

    host.close().await;
}

#[tokio::test]
async fn concurrent_reload_during_swap_verifies_expected_sha256_and_chains() {
    let jobs = Arc::new(AtomicU64::new(0));
    let w2_entered_init = Arc::new(tokio::sync::Notify::new());
    let w2_release_init = Arc::new(tokio::sync::Notify::new());

    let w2_entered = Arc::clone(&w2_entered_init);
    let w2_release = Arc::clone(&w2_release_init);
    let w2_script: ScriptFn = Arc::new(move |pid, read_half, mut write_half| {
        let entered = Arc::clone(&w2_entered);
        let release = Arc::clone(&w2_release);
        Box::pin(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                let Some(id) = val.get("id").cloned() else {
                    continue;
                };
                let reply = match method {
                    "initialize" => {
                        entered.notify_one();
                        release.notified().await;
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-11-25",
                                "capabilities": { "tools": { "listChanged": false } },
                                "serverInfo": { "name": "agyrs", "version": "3.0.0" }
                            }
                        })
                    }
                    "tools/list" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": [{"name": "a"}] }
                    }),
                    "agyrs/drainStatus" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "active_jobs": 0,
                            "running_foreground": 0,
                            "has_checkpoints": false,
                            "pid": pid
                        }
                    }),
                    _ => json!({"jsonrpc": "2.0", "id": id, "result": {"pid": pid}}),
                };
                let _ = write_framed(&mut write_half, WireFormat::Ndjson, reply.to_string()).await;
            }
        })
    });

    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            811,
            Some("sha_v1".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
        Ok((812, Some("sha_v2".into()), w2_script)),
        Ok((
            813,
            Some("sha_v3".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    // First reload starts swapping W1 -> W2 (sha_v2), pausing inside W2 initialize.
    let (tx1, rx1) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: Some("sha_v2".into()),
            force: false,
            reply: tx1,
        }))
        .await
        .unwrap();
    timeout(Duration::from_secs(3), w2_entered_init.notified())
        .await
        .unwrap();

    // An unqualified force already observes W1 -> W2. Only the caller
    // requiring a different SHA should wait for a second replacement.
    let (reply, forced) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply,
        }))
        .await
        .unwrap();

    // While Swapping to sha_v2 is in flight, a second reload arrives demanding sha_v3.
    let (tx2, rx2) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: Some("sha_v3".into()),
            force: false,
            reply: tx2,
        }))
        .await
        .unwrap();
    let (stx, srx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Status(StatusRequest { reply: stx }))
        .await
        .unwrap();
    let _ = timeout(Duration::from_secs(3), srx).await.unwrap().unwrap();

    w2_release_init.notify_one();

    let out1 = timeout(Duration::from_secs(3), rx1).await.unwrap().unwrap();
    assert!(out1.ok);
    assert_eq!(out1.new_worker_pid, Some(812));
    let forced = timeout(Duration::from_secs(3), forced)
        .await
        .unwrap()
        .unwrap();
    assert!(forced.ok);
    assert_eq!(forced.new_worker_pid, Some(812));

    let out2 = timeout(Duration::from_secs(3), rx2).await.unwrap().unwrap();
    assert!(out2.ok);
    assert_eq!(out2.status, "reloaded");
    assert_eq!(
        out2.new_worker_pid,
        Some(813),
        "concurrent reload demanding sha_v3 must chain past sha_v2 to W3"
    );

    host.close().await;
}

#[tokio::test]
async fn stale_reverse_rpc_reply_is_dropped_after_swap() {
    let jobs = Arc::new(AtomicU64::new(0));
    let w2_received = Arc::new(Mutex::new(Vec::<String>::new()));

    let w1_script: ScriptFn = Arc::new(|pid, read_half, mut write_half| {
        Box::pin(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                let Some(id) = val.get("id").cloned() else {
                    continue;
                };
                if method == "tools/call" {
                    let rev = json!({"jsonrpc": "2.0", "id": 901, "method": "roots/list"});
                    let _ =
                        write_framed(&mut write_half, WireFormat::Ndjson, rev.to_string()).await;
                    let ok = json!({"jsonrpc": "2.0", "id": id, "result": {"pid": pid}});
                    let _ = write_framed(&mut write_half, WireFormat::Ndjson, ok.to_string()).await;
                    continue;
                }
                let reply = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": { "tools": { "listChanged": false } },
                            "serverInfo": { "name": "agyrs", "version": "3.0.0" }
                        }
                    }),
                    "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": []}}),
                    "agyrs/drainStatus" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "active_jobs": 0,
                            "running_foreground": 0,
                            "has_checkpoints": false,
                            "pid": pid
                        }
                    }),
                    _ => json!({"jsonrpc": "2.0", "id": id, "result": {"pid": pid}}),
                };
                let _ = write_framed(&mut write_half, WireFormat::Ndjson, reply.to_string()).await;
            }
        })
    });

    let w2_log = Arc::clone(&w2_received);
    let w2_script: ScriptFn = Arc::new(move |pid, read_half, mut write_half| {
        let log = Arc::clone(&w2_log);
        Box::pin(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                log.lock().push(trimmed.to_string());
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                let Some(id) = val.get("id").cloned() else {
                    continue;
                };
                let reply = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": { "tools": { "listChanged": false } },
                            "serverInfo": { "name": "agyrs", "version": "3.0.0" }
                        }
                    }),
                    "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": []}}),
                    _ => json!({"jsonrpc": "2.0", "id": id, "result": {"pid": pid}}),
                };
                let _ = write_framed(&mut write_half, WireFormat::Ndjson, reply.to_string()).await;
            }
        })
    });

    let _ = jobs;
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((821, Some("s1".into()), w1_script)),
        Ok((822, Some("s2".into()), w2_script)),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "a", "arguments": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let rev = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    let remapped_id = rev["id"].as_str().unwrap().to_string();
    assert!(remapped_id.starts_with("__agyrs_w1_"));
    let call_reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(call_reply["id"], 10);

    // Swap W1 -> W2 BEFORE host answers W1's reverse request.
    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx,
        }))
        .await
        .unwrap();
    let out = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert_eq!(out.new_worker_pid, Some(822));

    // Host sends late response for W1's reverse request, followed by ping.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": remapped_id, "result": {"roots": []}}).to_string(),
    )
    .await
    .unwrap();
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    let ping_res = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(ping_res["result"]["pid"], 822);

    let seen = w2_received.lock().clone();
    assert!(
        seen.iter()
            .all(|msg| !msg.contains("roots") && !msg.contains("__agyrs_w1_")),
        "stale W1 reverse-RPC reply must be dropped before reaching W2: {seen:?}"
    );

    host.close().await;
}

#[tokio::test]
async fn supervisor_recovers_from_active_worker_broken_pipe_without_exiting() {
    let w1_stdin_closed = Arc::new(tokio::sync::Notify::new());
    let w1_release_stdout = Arc::new(tokio::sync::Notify::new());
    let w2_stdin_closed = Arc::new(tokio::sync::Notify::new());
    let w2_release_stdout = Arc::new(tokio::sync::Notify::new());

    let make_stdin_drop_script = |stdin_closed: Arc<tokio::sync::Notify>,
                                  release_stdout: Arc<tokio::sync::Notify>|
     -> ScriptFn {
        Arc::new(move |pid, read_half, mut write_half| {
            let stdin_closed = Arc::clone(&stdin_closed);
            let release_stdout = Arc::clone(&release_stdout);
            Box::pin(async move {
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                    let Some(id) = val.get("id").cloned() else {
                        continue;
                    };
                    let reply = match method {
                        "initialize" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-11-25",
                                "capabilities": { "tools": { "listChanged": false } },
                                "serverInfo": { "name": "agyrs", "version": "3.0.0" }
                            }
                        }),
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "tools": [{"name": "a"}] }
                        }),
                        _ => json!({ "jsonrpc": "2.0", "id": id, "result": { "pid": pid } }),
                    };
                    let _ =
                        write_framed(&mut write_half, WireFormat::Ndjson, reply.to_string()).await;
                    if method == "ping" {
                        // Drop stdin read half while keeping stdout open so the next active.stdin
                        // write deterministically hits BrokenPipe before the reader reaches EOF.
                        drop(reader);
                        stdin_closed.notify_one();
                        release_stdout.notified().await;
                        break;
                    }
                }
            })
        })
    };

    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            901,
            Some("s1".into()),
            make_stdin_drop_script(Arc::clone(&w1_stdin_closed), Arc::clone(&w1_release_stdout)),
        )),
        Ok((
            902,
            Some("s2".into()),
            make_stdin_drop_script(Arc::clone(&w2_stdin_closed), Arc::clone(&w2_release_stdout)),
        )),
        Ok((
            903,
            Some("s3".into()),
            scripted_worker(vec![json!({"name": "a"})], Arc::clone(&jobs), "normal"),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    // Trigger W1 to drop its stdin pipe after serving id=2.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        901
    );
    timeout(Duration::from_secs(3), w1_stdin_closed.notified())
        .await
        .unwrap();

    // Send id=3 while W1's stdin is broken -> supervisor recovers W2 and serves id=3 on W2.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 3, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    let ping3 = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(ping3["id"], 3);
    assert_eq!(ping3["result"]["pid"], 902);
    w1_release_stdout.notify_one();

    // W2 dropped its stdin after answering ping id=3; trigger reload so start_drain_probe hits BrokenPipe.
    timeout(Duration::from_secs(3), w2_stdin_closed.notified())
        .await
        .unwrap();
    let (tx, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx,
        }))
        .await
        .unwrap();
    let reload_out = timeout(Duration::from_secs(3), rx).await.unwrap().unwrap();
    assert!(!reload_out.ok);
    assert_eq!(reload_out.status, "failed");
    w2_release_stdout.notify_one();

    // Supervisor stays alive on W3 and serves subsequent requests cleanly.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 4, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    let ping4 = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(ping4["id"], 4);
    assert_eq!(ping4["result"]["pid"], 903);

    host.close().await;
}

#[test]
fn reload_cli_warns_when_hot_reload_resets_checkpoints() {
    let reset_entry = json!({
        "ok": true,
        "status": "reloaded",
        "pid": 1234,
        "old_worker_pid": 100,
        "new_worker_pid": 200,
        "elapsed_ms": 42,
        "checkpoints_reset": true
    });
    let warned = super::reload_cli::format_human_line(&reset_entry, false);
    assert!(
        warned.starts_with("Reloaded supervisor pid=1234: worker 100 -> 200 (42ms)"),
        "unexpected prefix: {warned}"
    );
    let warned_lower = warned.to_ascii_lowercase();
    assert!(
        warned_lower.contains("warning") && warned_lower.contains("checkpoints"),
        "expected explicit checkpoint-reset warning, got: {warned}"
    );

    let clean_entry = json!({
        "ok": true,
        "status": "reloaded",
        "pid": 1234,
        "old_worker_pid": 100,
        "new_worker_pid": 200,
        "elapsed_ms": 42,
        "checkpoints_reset": false
    });
    let clean = super::reload_cli::format_human_line(&clean_entry, false);
    assert_eq!(
        clean,
        "Reloaded supervisor pid=1234: worker 100 -> 200 (42ms)"
    );
    assert!(!clean.to_ascii_lowercase().contains("warning"));
    assert!(!clean.to_ascii_lowercase().contains("checkpoint"));

    let multi_json = super::reload_cli::format_json_outcome(&[clean_entry, reset_entry], true);
    assert_eq!(multi_json.exit_code, 0);
    let parsed: Value = serde_json::from_str(&multi_json.stdout).unwrap();
    assert_eq!(parsed["matched"], 2);
    assert_eq!(parsed["status"], "reloaded");
    assert_eq!(parsed["checkpoints_reset"], true);
    assert_eq!(parsed["results"][0]["checkpoints_reset"], false);
    assert_eq!(parsed["results"][1]["checkpoints_reset"], true);

    let status_entry = json!({
        "ok": true,
        "pid": 1234,
        "state": "running",
        "worker_pid": 200,
        "reload_pending": false
    });
    let status_json = super::reload_cli::format_json_outcome(&[status_entry], true);
    let status_parsed: Value = serde_json::from_str(&status_json.stdout).unwrap();
    assert!(status_parsed.get("checkpoints_reset").is_none());
}

#[test]
fn mixed_reload_reports_only_workers_that_actually_switched() {
    let results = [
        json!({"ok": true, "status": "reloaded"}),
        json!({"ok": true, "status": "deferred"}),
    ];
    let out = super::reload_cli::format_json_outcome(&results, true);
    let data: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(data["status"], "deferred");
    assert_eq!(data["matched"], 2);
    assert_eq!(
        data["counts"],
        json!({"reloaded":1,"unchanged":0,"deferred":1,"failed":0})
    );
    assert_eq!(out.exit_code, 0);
}

struct MockDiskState {
    stamp: FileStamp,
    sha256: String,
}

struct DriftMockSpawner {
    inner: MockSpawner,
    disk: Mutex<Option<MockDiskState>>,
}

impl DriftMockSpawner {
    fn set_disk(&self, stamp: FileStamp, sha256: impl Into<String>) {
        *self.disk.lock() = Some(MockDiskState {
            stamp,
            sha256: sha256.into(),
        });
    }
}

impl WorkerSpawner for DriftMockSpawner {
    fn spawn_worker(&self) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>> {
        self.inner.spawn_worker()
    }

    fn disk_stamp(&self) -> Option<FileStamp> {
        self.disk.lock().as_ref().map(|d| d.stamp)
    }

    fn disk_sha256(&self) -> Option<String> {
        self.disk.lock().as_ref().map(|d| d.sha256.clone())
    }
}

#[tokio::test]
async fn passive_drift_check_triggers_blue_green_reload_after_regular_tools_call() {
    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(DriftMockSpawner {
        inner: MockSpawner::new(vec![
            Ok((
                510,
                Some("sha_v1".into()),
                scripted_worker(vec![json!({"name": "tool_a"})], Arc::clone(&jobs), "normal"),
            )),
            Ok((
                520,
                Some("sha_v2".into()),
                scripted_worker(
                    vec![json!({"name": "tool_a"}), json!({"name": "tool_b"})],
                    Arc::clone(&jobs),
                    "normal",
                ),
            )),
        ]),
        disk: Mutex::new(Some(MockDiskState {
            stamp: [1, 510, 100],
            sha256: "sha_v1".into(),
        })),
    });
    let spawner_dyn = Arc::clone(&spawner);
    let mut host = ProxyHost::start(spawner_dyn).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
    )
    .await
    .unwrap();

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    let list_reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(list_reply["result"]["tools"].as_array().unwrap().len(), 1);

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "tool_a"}})
            .to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        510
    );

    // Simulate external binary replacement on disk without any Named Pipe Reload command
    // or idle notification; only a regular tools/call round-trip follows after the interval.
    spawner.set_disk([1, 520, 100], "sha_v2");
    tokio::time::sleep(super::traffic::DRIFT_STAT_INTERVAL + Duration::from_millis(30)).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "tool_a"}})
            .to_string(),
    )
    .await
    .unwrap();
    let call4 = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(call4["id"], 4);
    assert_eq!(call4["result"]["pid"], 510);

    // Completing id=4 returns the supervisor to idle, triggering passive drift check and
    // automatic blue-green handover to W2 (which advertises tool_b).
    let notif = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(notif["method"], "notifications/tools/list_changed");

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "tool_b"}})
            .to_string(),
    )
    .await
    .unwrap();
    let call5 = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(call5["id"], 5);
    assert_eq!(call5["result"]["pid"], 520);

    let (stx, srx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Status(StatusRequest { reply: stx }))
        .await
        .unwrap();
    let st = timeout(Duration::from_secs(3), srx).await.unwrap().unwrap();
    assert_eq!(st.state, "running");
    assert_eq!(st.worker_pid, 520);
    assert_eq!(st.worker_sha256.as_deref(), Some("sha_v2"));

    host.close().await;
}

#[tokio::test]
async fn reload_control_propagates_and_respects_custom_timeout_ms() {
    use super::control::{
        MAX_RELOAD_TIMEOUT_MS, MIN_RELOAD_TIMEOUT_MS, ReloadOutcome, handle_control_conn,
        resolve_reload_wait_timeout,
    };
    use super::reload_cli::{build_control_frame, parse_reload_args};
    use agyrs_mcp::ipc::{read_bounded_ndjson_line_buf, write_ndjson_value};

    // 1. CLI parser + frame builder serialize caller --timeout-ms into control request.
    let opts = parse_reload_args(&["--timeout-ms".into(), "45000".into(), "--force".into()])
        .expect("valid reload args")
        .expect("opts");
    assert_eq!(opts.timeout_ms, 45_000);
    let token = "0123456789abcdef0123456789abcdef";
    let frame = build_control_frame(token, &opts);
    assert_eq!(frame["op"], "reload");
    assert_eq!(frame["timeout_ms"], 45_000);
    assert_eq!(frame["force"], true);

    // 2. Server timeout resolver clamps to [MIN, MAX] and preserves 22s default for older clients.
    assert_eq!(
        resolve_reload_wait_timeout(&json!({"op": "reload"})),
        Duration::from_millis(22_000)
    );
    assert_eq!(
        resolve_reload_wait_timeout(&frame),
        Duration::from_millis(45_000)
    );
    assert_eq!(
        resolve_reload_wait_timeout(&json!({"timeout_ms": 10})),
        Duration::from_millis(MIN_RELOAD_TIMEOUT_MS)
    );
    assert_eq!(
        resolve_reload_wait_timeout(&json!({"timeout_ms": 999_999})),
        Duration::from_millis(MAX_RELOAD_TIMEOUT_MS)
    );

    // 3. Control server honors short caller timeout_ms instead of waiting 22s.
    let short_opts = parse_reload_args(&["--timeout-ms".into(), "250".into()])
        .expect("valid short timeout")
        .expect("opts");
    let short_frame = build_control_frame(token, &short_opts);
    let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
    let (client_io, server_io) = tokio::io::duplex(4096);
    let server_task = tokio::spawn(async move {
        handle_control_conn(server_io, token, &cmd_tx).await;
    });
    let (client_read, mut client_write) = tokio::io::split(client_io);
    let mut client_reader = BufReader::new(client_read);
    write_ndjson_value(&mut client_write, &short_frame)
        .await
        .expect("write short reload frame");
    let _held_req = timeout(Duration::from_secs(1), cmd_rx.recv())
        .await
        .expect("control command received")
        .expect("command");
    let reply_line = timeout(
        Duration::from_secs(2),
        read_bounded_ndjson_line_buf(&mut client_reader, 4096),
    )
    .await
    .expect("short custom timeout_ms must time out well before 22s")
    .expect("read line")
    .expect("response line");
    let reply: Value = serde_json::from_str(&reply_line).expect("json reply");
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["status"], "failed");
    assert_eq!(reply["error"], "reload request timed out");
    timeout(Duration::from_secs(1), server_task)
        .await
        .expect("server task finished")
        .expect("server join");

    // 4. Control server delivers reload outcome cleanly when custom long timeout_ms is supplied.
    let (cmd_tx2, mut cmd_rx2) = mpsc::channel(4);
    let (client_io2, server_io2) = tokio::io::duplex(4096);
    let server_task2 = tokio::spawn(async move {
        handle_control_conn(server_io2, "reload-fixture-token", &cmd_tx2).await;
    });
    let (client_read2, mut client_write2) = tokio::io::split(client_io2);
    let mut client_reader2 = BufReader::new(client_read2);
    // Captured v4.1.0 wire shape, independent of the current client serializer.
    let historical = br#"{"v":1,"op":"reload","token":"reload-fixture-token","expected_sha256":null,"force":true,"timeout_ms":45000}
"#;
    client_write2
        .write_all(historical)
        .await
        .expect("write v4.1.0 reload frame");
    let Some(ControlCommand::Reload(req)) = timeout(Duration::from_secs(1), cmd_rx2.recv())
        .await
        .expect("control command 2 received")
    else {
        panic!("expected Reload control command");
    };
    assert!(req.force);
    assert!(req.expected_sha256.is_none());
    let _ = req.reply.send(ReloadOutcome {
        ok: true,
        status: "reloaded",
        pid: 1,
        old_worker_pid: 10,
        new_worker_pid: Some(20),
        requested_sha: None,
        active_sha: None,
        active_jobs: 0,
        running_foreground: 0,
        checkpoints_reset: false,
        elapsed_ms: 25,
        error: None,
    });
    let ok_line = timeout(
        Duration::from_secs(2),
        read_bounded_ndjson_line_buf(&mut client_reader2, 4096),
    )
    .await
    .expect("ok reply timeout")
    .expect("read ok line")
    .expect("ok line");
    let ok_val: Value = serde_json::from_str(&ok_line).expect("ok json");
    assert_eq!(ok_val["ok"], true);
    assert_eq!(ok_val["status"], "reloaded");
    assert_eq!(ok_val["new_worker_pid"], 20);
    timeout(Duration::from_secs(1), server_task2)
        .await
        .expect("server task 2 finished")
        .expect("server join 2");
}

#[derive(Clone)]
struct ReplayWorkerConfig {
    drain_ws: Option<Vec<&'static str>>,
    drain_active: Option<Vec<&'static str>>,
    restore_not_found: bool,
    crash_on_call: bool,
}

type SeenRpcCalls = Arc<Mutex<Vec<(String, Option<Value>)>>>;

fn make_replay_worker(cfg: ReplayWorkerConfig, seen: SeenRpcCalls) -> ScriptFn {
    make_replay_worker_with_default(cfg, None, seen)
}

fn make_replay_worker_with_default(
    cfg: ReplayWorkerConfig,
    drain_session_default: Option<Option<&'static str>>,
    seen: SeenRpcCalls,
) -> ScriptFn {
    Arc::new(move |pid, read_half, mut write_half| {
        let cfg = cfg.clone();
        let seen = Arc::clone(&seen);
        Box::pin(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let method = val
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                seen.lock()
                    .push((method.clone(), val.get("params").cloned()));
                let Some(id) = val.get("id").cloned() else {
                    continue;
                };
                if cfg.crash_on_call && method == "tools/call" {
                    break;
                }
                let frame = match method.as_str() {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": { "tools": { "listChanged": false } },
                            "serverInfo": { "name": "agyrs", "version": "3.0.0" }
                        }
                    }),
                    "tools/list" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": [{"name": "a"}] }
                    }),
                    "agyrs/drainStatus" => {
                        let mut result = serde_json::Map::new();
                        result.insert("active_jobs".into(), json!(0));
                        result.insert("running_foreground".into(), json!(0));
                        result.insert("has_checkpoints".into(), json!(false));
                        result.insert("pid".into(), json!(pid));
                        if let Some(ref ws) = cfg.drain_ws {
                            result.insert("workspace_roots".into(), json!(ws));
                        }
                        if let Some(ref active) = cfg.drain_active {
                            result.insert("active_roots".into(), json!(active));
                        }
                        if let Some(default_root) = drain_session_default {
                            result.insert("session_default_root".into(), json!(default_root));
                        }
                        json!({ "jsonrpc": "2.0", "id": id, "result": Value::Object(result) })
                    }
                    "agyrs/restoreRoots" => {
                        if cfg.restore_not_found {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32601, "message": "Method not found" }
                            })
                        } else {
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } })
                        }
                    }
                    _ => json!({ "jsonrpc": "2.0", "id": id, "result": { "pid": pid } }),
                };
                let _ = write_framed(&mut write_half, WireFormat::Ndjson, frame.to_string()).await;
            }
        })
    })
}

#[tokio::test]
async fn drain_status_caches_roots_and_replays_restore_roots_on_reload_and_crash() {
    let w1_seen = Arc::new(Mutex::new(Vec::new()));
    let w2_seen = Arc::new(Mutex::new(Vec::new()));
    let w3_seen = Arc::new(Mutex::new(Vec::new()));
    let w4_seen = Arc::new(Mutex::new(Vec::new()));
    let w5_seen = Arc::new(Mutex::new(Vec::new()));

    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            910,
            Some("s1".into()),
            make_replay_worker(
                ReplayWorkerConfig {
                    drain_ws: Some(vec!["d:/ws-a", "d:/ws-b"]),
                    drain_active: Some(vec!["d:/ws-a"]),
                    restore_not_found: false,
                    crash_on_call: false,
                },
                Arc::clone(&w1_seen),
            ),
        )),
        Ok((
            920,
            Some("s2".into()),
            make_replay_worker(
                ReplayWorkerConfig {
                    drain_ws: Some(vec!["d:/ws-a", "d:/ws-b"]),
                    drain_active: Some(vec!["d:/ws-a"]),
                    restore_not_found: false,
                    crash_on_call: true,
                },
                Arc::clone(&w2_seen),
            ),
        )),
        Ok((
            930,
            Some("s3".into()),
            make_replay_worker(
                ReplayWorkerConfig {
                    drain_ws: Some(vec!["d:/ws-b"]),
                    drain_active: Some(vec![]),
                    restore_not_found: false,
                    crash_on_call: false,
                },
                Arc::clone(&w3_seen),
            ),
        )),
        Ok((
            940,
            Some("s4".into()),
            make_replay_worker(
                ReplayWorkerConfig {
                    drain_ws: None,
                    drain_active: None,
                    restore_not_found: true,
                    crash_on_call: false,
                },
                Arc::clone(&w4_seen),
            ),
        )),
        Ok((
            950,
            Some("s5".into()),
            make_replay_worker(
                ReplayWorkerConfig {
                    drain_ws: Some(vec!["d:/ws-b"]),
                    drain_active: Some(vec![]),
                    restore_not_found: false,
                    crash_on_call: false,
                },
                Arc::clone(&w5_seen),
            ),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {"roots": {}}}}).to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
    )
    .await
    .unwrap();

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    // 1. Hot-reload W1 -> W2: W2 receives agyrs/restoreRoots between initialized and tools/list.
    let (tx1, rx1) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx1,
        }))
        .await
        .unwrap();
    let out1 = timeout(Duration::from_secs(3), rx1).await.unwrap().unwrap();
    assert!(out1.ok);
    assert_eq!(out1.new_worker_pid, Some(920));

    let w2_log = w2_seen.lock().clone();
    let w2_methods: Vec<&str> = w2_log.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        w2_methods,
        vec![
            "initialize",
            "notifications/initialized",
            "agyrs/restoreRoots",
            "tools/list",
        ]
    );
    assert_eq!(
        w2_log[2].1,
        Some(json!({
            "workspace_roots": ["d:/ws-a", "d:/ws-b"],
            "active_roots": ["d:/ws-a"],
        }))
    );

    // 2. W2 crashes on tools/call -> crash recovery respawns W3 and replays cached roots.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "a"}})
            .to_string(),
    )
    .await
    .unwrap();
    let crash_err = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(crash_err["id"], 10);
    assert_eq!(crash_err["error"]["code"], -32603);

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 11, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        930
    );
    let w3_log = w3_seen.lock().clone();
    let w3_methods: Vec<&str> = w3_log.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        &w3_methods[..4],
        &[
            "initialize",
            "notifications/initialized",
            "agyrs/restoreRoots",
            "tools/list",
        ]
    );
    assert_eq!(
        w3_log[2].1,
        Some(json!({
            "workspace_roots": ["d:/ws-a", "d:/ws-b"],
            "active_roots": ["d:/ws-a"],
        }))
    );

    // 3. Reload W3 -> W4: W3 updates cached roots to [ws-b], active=[]; W4 returns -32601 and succeeds.
    let (tx2, rx2) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx2,
        }))
        .await
        .unwrap();
    let out2 = timeout(Duration::from_secs(3), rx2).await.unwrap().unwrap();
    assert!(out2.ok, "W4 returning -32601 on restoreRoots must succeed");
    assert_eq!(out2.new_worker_pid, Some(940));
    assert_eq!(
        w4_seen.lock()[2].1,
        Some(json!({
            "workspace_roots": ["d:/ws-b"],
            "active_roots": [],
        }))
    );

    // 4. Reload W4 -> W5: W4 omits root keys from drainStatus -> supervisor retains W3's latest roots.
    let (tx3, rx3) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx3,
        }))
        .await
        .unwrap();
    let out3 = timeout(Duration::from_secs(3), rx3).await.unwrap().unwrap();
    assert!(out3.ok);
    assert_eq!(out3.new_worker_pid, Some(950));
    assert_eq!(
        w5_seen.lock()[2].1,
        Some(json!({
            "workspace_roots": ["d:/ws-b"],
            "active_roots": [],
        }))
    );

    host.close().await;
}

#[tokio::test]
async fn roots_list_changed_invalidates_cached_roots_before_crash_recovery() {
    let w1_seen = Arc::new(Mutex::new(Vec::new()));
    let w2_seen = Arc::new(Mutex::new(Vec::new()));
    let w3_seen = Arc::new(Mutex::new(Vec::new()));

    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            960,
            Some("s1".into()),
            make_replay_worker(
                ReplayWorkerConfig {
                    drain_ws: Some(vec!["d:/ws-old"]),
                    drain_active: Some(vec!["d:/ws-old"]),
                    restore_not_found: false,
                    crash_on_call: false,
                },
                Arc::clone(&w1_seen),
            ),
        )),
        Ok((
            970,
            Some("s2".into()),
            make_replay_worker(
                ReplayWorkerConfig {
                    drain_ws: None,
                    drain_active: None,
                    restore_not_found: false,
                    crash_on_call: true,
                },
                Arc::clone(&w2_seen),
            ),
        )),
        Ok((
            980,
            Some("s3".into()),
            make_replay_worker(
                ReplayWorkerConfig {
                    drain_ws: None,
                    drain_active: None,
                    restore_not_found: false,
                    crash_on_call: false,
                },
                Arc::clone(&w3_seen),
            ),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {"roots": {}}}}).to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
    )
    .await
    .unwrap();

    // Hot-reload W1 -> W2 so supervisor caches ["d:/ws-old"].
    let (tx1, rx1) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx1,
        }))
        .await
        .unwrap();
    let out1 = timeout(Duration::from_secs(3), rx1).await.unwrap().unwrap();
    assert!(out1.ok);
    assert_eq!(out1.new_worker_pid, Some(970));

    // Host notifies roots changed, then W2 crashes before another reload occurs.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/roots/list_changed"}).to_string(),
    )
    .await
    .unwrap();
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "a"}})
            .to_string(),
    )
    .await
    .unwrap();
    let crash_err = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(crash_err["id"], 10);
    assert_eq!(crash_err["error"]["code"], -32603);

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 11, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        980
    );

    let w3_methods: Vec<String> = w3_seen.lock().iter().map(|(m, _)| m.clone()).collect();
    assert!(
        !w3_methods.iter().any(|m| m == "agyrs/restoreRoots"),
        "stale cached roots must not be replayed after notifications/roots/list_changed: {w3_methods:?}"
    );
    assert_eq!(
        &w3_methods[..3],
        &["initialize", "notifications/initialized", "tools/list"]
    );

    host.close().await;
}

#[tokio::test]
async fn drain_status_preserves_and_clears_session_default_root_on_reload() {
    let w1_seen = Arc::new(Mutex::new(Vec::new()));
    let w2_seen = Arc::new(Mutex::new(Vec::new()));
    let w3_seen = Arc::new(Mutex::new(Vec::new()));

    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((
            1010,
            Some("s1".into()),
            make_replay_worker_with_default(
                ReplayWorkerConfig {
                    drain_ws: Some(vec![]),
                    drain_active: Some(vec!["d:/single-root"]),
                    restore_not_found: false,
                    crash_on_call: false,
                },
                Some(Some("d:/single-root")),
                Arc::clone(&w1_seen),
            ),
        )),
        Ok((
            1020,
            Some("s2".into()),
            make_replay_worker_with_default(
                ReplayWorkerConfig {
                    drain_ws: Some(vec![]),
                    drain_active: Some(vec!["d:/root-a", "d:/root-b"]),
                    restore_not_found: false,
                    crash_on_call: false,
                },
                Some(None),
                Arc::clone(&w2_seen),
            ),
        )),
        Ok((
            1030,
            Some("s3".into()),
            make_replay_worker_with_default(
                ReplayWorkerConfig {
                    drain_ws: Some(vec![]),
                    drain_active: Some(vec![]),
                    restore_not_found: false,
                    crash_on_call: false,
                },
                None,
                Arc::clone(&w3_seen),
            ),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
    )
    .await
    .unwrap();

    // 1. W1 -> W2 preserves session_default_root from drainStatus.
    let (tx1, rx1) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx1,
        }))
        .await
        .unwrap();
    let out1 = timeout(Duration::from_secs(3), rx1).await.unwrap().unwrap();
    assert!(out1.ok);
    assert_eq!(
        w2_seen.lock()[2].1,
        Some(json!({
            "workspace_roots": [],
            "active_roots": ["d:/single-root"],
            "session_default_root": "d:/single-root",
        }))
    );

    // 2. W2 clears session_default_root to null -> W3 receives restoreRoots without session_default_root.
    let (tx2, rx2) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply: tx2,
        }))
        .await
        .unwrap();
    let out2 = timeout(Duration::from_secs(3), rx2).await.unwrap().unwrap();
    assert!(out2.ok);
    assert_eq!(
        w3_seen.lock()[2].1,
        Some(json!({
            "workspace_roots": [],
            "active_roots": ["d:/root-a", "d:/root-b"],
        }))
    );

    host.close().await;
}

#[tokio::test]
async fn supervisor_keeps_cancelled_mutating_tool_in_flight_until_worker_reply_or_crash() {
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;

    let w1_call_started = Arc::new(Notify::new());
    let w1_cancel_seen = Arc::new(Notify::new());
    let w1_release_reply = Arc::new(Notify::new());
    let w1_replied = Arc::new(AtomicBool::new(false));
    let w1_seen_drain_before_reply = Arc::new(AtomicBool::new(false));

    let w1_started = Arc::clone(&w1_call_started);
    let w1_cancel = Arc::clone(&w1_cancel_seen);
    let w1_release = Arc::clone(&w1_release_reply);
    let w1_replied_flag = Arc::clone(&w1_replied);
    let w1_drain_flag = Arc::clone(&w1_seen_drain_before_reply);
    let w1_script: ScriptFn = Arc::new(move |pid, read_half, mut write_half| {
        let started = Arc::clone(&w1_started);
        let cancelled = Arc::clone(&w1_cancel);
        let release = Arc::clone(&w1_release);
        let replied = Arc::clone(&w1_replied_flag);
        let drain_before = Arc::clone(&w1_drain_flag);
        Box::pin(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            let (tx_out, mut rx_out) = mpsc::channel::<String>(16);
            let writer_task = tokio::spawn(async move {
                while let Some(msg) = rx_out.recv().await {
                    if write_framed(&mut write_half, WireFormat::Ndjson, msg)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "notifications/cancelled" {
                    cancelled.notify_one();
                    continue;
                }
                let Some(id) = val.get("id").cloned() else {
                    continue;
                };
                match method {
                    "initialize" => {
                        let _ = tx_out
                            .send(
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": "2025-11-25",
                                        "capabilities": { "tools": { "listChanged": false } },
                                        "serverInfo": { "name": "agyrs", "version": "4.0.0" }
                                    }
                                })
                                .to_string(),
                            )
                            .await;
                    }
                    "tools/list" => {
                        let _ = tx_out
                            .send(
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "tools": [{"name": "apply_edits"}, {"name": "checkpoint"}] }
                                })
                                .to_string(),
                            )
                            .await;
                    }
                    "tools/call" => {
                        started.notify_one();
                        let tx_reply = tx_out.clone();
                        let rel = Arc::clone(&release);
                        let rep = Arc::clone(&replied);
                        tokio::spawn(async move {
                            rel.notified().await;
                            rep.store(true, Ordering::SeqCst);
                            let _ = tx_reply
                                .send(
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "content": [{ "type": "text", "text": "rolled back" }],
                                            "isError": true
                                        }
                                    })
                                    .to_string(),
                                )
                                .await;
                        });
                    }
                    "agyrs/drainStatus" => {
                        if !replied.load(Ordering::SeqCst) {
                            drain_before.store(true, Ordering::SeqCst);
                        }
                        let _ = tx_out
                            .send(
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "active_jobs": 0,
                                        "running_foreground": 0,
                                        "in_flight_requests": 0,
                                        "has_checkpoints": false,
                                        "pid": pid
                                    }
                                })
                                .to_string(),
                            )
                            .await;
                    }
                    "ping" => {
                        let _ = tx_out
                            .send(
                                json!({"jsonrpc": "2.0", "id": id, "result": { "pid": pid }})
                                    .to_string(),
                            )
                            .await;
                    }
                    _ => {}
                }
            }
            drop(tx_out);
            let _ = writer_task.await;
        })
    });

    let w2_call_started = Arc::new(Notify::new());
    let w2_cancel_seen = Arc::new(Notify::new());
    let w2_started = Arc::clone(&w2_call_started);
    let w2_cancel = Arc::clone(&w2_cancel_seen);
    let w2_script: ScriptFn = Arc::new(move |pid, read_half, mut write_half| {
        let started = Arc::clone(&w2_started);
        let cancelled = Arc::clone(&w2_cancel);
        Box::pin(async move {
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "notifications/cancelled" {
                    cancelled.notify_one();
                    // Simulate worker crash mid-rollback without sending a JSON-RPC reply.
                    break;
                }
                let Some(id) = val.get("id").cloned() else {
                    continue;
                };
                match method {
                    "initialize" => {
                        let _ = write_framed(
                            &mut write_half,
                            WireFormat::Ndjson,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2025-11-25",
                                    "capabilities": { "tools": { "listChanged": false } },
                                    "serverInfo": { "name": "agyrs", "version": "4.0.0" }
                                }
                            })
                            .to_string(),
                        )
                        .await;
                    }
                    "tools/list" => {
                        let _ = write_framed(
                            &mut write_half,
                            WireFormat::Ndjson,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "tools": [{"name": "apply_edits"}, {"name": "checkpoint"}] }
                            })
                            .to_string(),
                        )
                        .await;
                    }
                    "tools/call" => {
                        started.notify_one();
                    }
                    "ping" => {
                        let _ = write_framed(
                            &mut write_half,
                            WireFormat::Ndjson,
                            json!({"jsonrpc": "2.0", "id": id, "result": { "pid": pid }})
                                .to_string(),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        })
    });

    let jobs = Arc::new(AtomicU64::new(0));
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((811, Some("s1".into()), w1_script)),
        Ok((812, Some("s2".into()), w2_script)),
        Ok((
            813,
            Some("s3".into()),
            scripted_worker(
                vec![
                    json!({"name": "apply_edits"}),
                    json!({"name": "checkpoint"}),
                ],
                Arc::clone(&jobs),
                "normal",
            ),
        )),
    ]));
    let mut host = ProxyHost::start(spawner).await;

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    let _ = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;

    // 1. Cancelled `apply_edits` must remain tracked in `in_flight_client_reqs` until worker replies.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 60, "method": "tools/call", "params": {"name": "apply_edits", "arguments": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(3), w1_call_started.notified())
        .await
        .unwrap();

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 60}})
            .to_string(),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(3), w1_cancel_seen.notified())
        .await
        .unwrap();

    let (stx, srx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Status(StatusRequest { reply: stx }))
        .await
        .unwrap();
    let st = timeout(Duration::from_secs(3), srx).await.unwrap().unwrap();
    assert_eq!(
        st.running_foreground,
        Some(1),
        "cancelled apply_edits must remain in supervisor in_flight_client_reqs"
    );

    // Initiate Reload while cancelled apply_edits is still rolling back -> stays in Draining, does NOT probe early.
    let (rtx, mut rrx) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: false,
            reply: rtx,
        }))
        .await
        .unwrap();
    let (stx2, srx2) = oneshot::channel();
    host.commands
        .send(ControlCommand::Status(StatusRequest { reply: stx2 }))
        .await
        .unwrap();
    let st2 = timeout(Duration::from_secs(3), srx2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(st2.state, "draining");
    assert_eq!(st2.running_foreground, Some(1));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(rrx.try_recv().is_err(), "reload must wait during draining");
    assert!(
        !w1_seen_drain_before_reply.load(Ordering::SeqCst),
        "supervisor must not probe drainStatus before cancelled apply_edits replies"
    );

    // Worker replies for cancelled apply_edits -> host gets reply & supervisor swaps cleanly to W2.
    w1_release_reply.notify_one();
    let reply60 = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(reply60["id"], 60);
    assert_eq!(reply60["result"]["isError"], true);

    let reloaded = timeout(Duration::from_secs(3), rrx).await.unwrap().unwrap();
    assert!(reloaded.ok, "unexpected reload error: {:?}", reloaded.error);
    assert_eq!(reloaded.status, "reloaded");
    assert_eq!(reloaded.new_worker_pid, Some(812));

    // 2. Cancelled prefixed `agyrs_agyrs_checkpoint` where worker crashes mid-rollback must still emit -32603 to host with id.
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 61, "method": "tools/call", "params": {"name": "agyrs_agyrs_checkpoint", "arguments": {}}})
            .to_string(),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(3), w2_call_started.notified())
        .await
        .unwrap();

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 61}})
            .to_string(),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(3), w2_cancel_seen.notified())
        .await
        .unwrap();

    let crash_err = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(
        crash_err["id"], 61,
        "crash during cancelled checkpoint must return -32603 with original id: {crash_err}"
    );
    assert_eq!(crash_err["error"]["code"], -32603);

    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        json!({"jsonrpc": "2.0", "id": 62, "method": "ping", "params": {}}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        813
    );

    host.close().await;
}
