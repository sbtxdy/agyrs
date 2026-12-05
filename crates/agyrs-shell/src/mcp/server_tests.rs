use super::*;
use crate::jobs::{AuditTarget, JobRegistry, RegistryLimits};
use crate::shared::tools::TOOL_NAMES;
use agyrs_core::mcp_proto::create_peer;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

struct TestClient {
    writer: tokio::io::WriteHalf<DuplexStream>,
    reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
    next_id: u64,
    buffered_notifications: Vec<Value>,
    buffered_requests: Vec<Value>,
}

impl TestClient {
    fn new(stream: DuplexStream) -> Self {
        let (r, w) = tokio::io::split(stream);
        Self {
            writer: w,
            reader: BufReader::new(r),
            next_id: 1,
            buffered_notifications: Vec::new(),
            buffered_requests: Vec::new(),
        }
    }

    async fn send_raw(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn send_json(&mut self, msg: &Value) {
        let line = serde_json::to_string(msg).unwrap();
        self.send_raw(&line).await;
    }

    async fn read_frame(&mut self) -> Value {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(20), self.reader.read_line(&mut line))
            .await
            .expect("timed out reading JSON-RPC frame")
            .expect("read error");
        assert!(n > 0, "unexpected EOF on MCP server output");
        serde_json::from_str(line.trim()).expect("valid JSON-RPC frame")
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        self.wait_for_response(&json!(id)).await
    }

    async fn wait_for_response(&mut self, expected_id: &Value) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").is_some() {
                if frame.get("id").is_some() {
                    self.buffered_requests.push(frame);
                } else {
                    self.buffered_notifications.push(frame);
                }
                continue;
            }
            if frame.get("id") == Some(expected_id) {
                return frame;
            }
        }
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC error for {name}: {resp}"
        );
        resp["result"].clone()
    }

    async fn call_tool_json(&mut self, name: &str, arguments: Value) -> Value {
        let res = self.call_tool(name, arguments).await;
        assert!(
            res.get("isError").and_then(Value::as_bool) != Some(true),
            "unexpected tool error for {name}: {res}"
        );
        serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}

async fn run_in_memory_session<F, Fut>(cfg: McpSessionConfig, client_fn: F)
where
    F: FnOnce(TestClient, Arc<McpSession>) -> Fut,
    Fut: Future<Output = ()>,
{
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (peer, driver) = create_peer();

    let mut cfg = cfg;
    if cfg.execution_config.is_none() {
        let jobs = Arc::new(JobRegistry::with_limits(RegistryLimits {
            audit_target: AuditTarget::Disabled,
            ..RegistryLimits::default()
        }));
        cfg.execution_config = Some(ExecutionServiceConfig {
            jobs,
            audit_target: AuditTarget::Disabled,
            ..ExecutionServiceConfig::default()
        });
    }
    let session = McpSession::with_config(peer, cfg);
    let session_run = Arc::clone(&session);
    let server_fut = async move {
        let _ = driver
            .run(
                BufReader::new(server_read),
                server_write,
                Arc::clone(&session_run),
            )
            .await;
        session_run.close().await;
    };
    let client_fut = client_fn(TestClient::new(client_io), Arc::clone(&session));
    tokio::join!(server_fut, client_fut);
    session.close().await;
}

#[tokio::test]
async fn handshake_tools_list_prompts_and_protocol_errors() {
    run_in_memory_session(
        McpSessionConfig::default(),
        |mut client, _session| async move {
            // Supported version is echoed verbatim.
            let init = client
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": { "name": "test", "version": "1" },
                    }),
                )
                .await;
            assert_eq!(init["result"]["protocolVersion"], json!("2025-11-25"));
            assert_eq!(
                init["result"]["serverInfo"]["name"],
                json!(crate::shared::PACKAGE_NAME)
            );
            assert_eq!(
                init["result"]["serverInfo"]["version"],
                json!(crate::shared::PACKAGE_VERSION)
            );
            assert_eq!(
                init["result"]["capabilities"]["tools"]["listChanged"],
                json!(false)
            );
            assert_eq!(
                init["result"]["capabilities"]["prompts"]["listChanged"],
                json!(false)
            );
            assert_eq!(
                init["result"]["capabilities"]["resources"]["subscribe"],
                json!(false)
            );
            assert_eq!(
                init["result"]["capabilities"]["resources"]["listChanged"],
                json!(false)
            );
            assert!(
                init["result"]["instructions"]
                    .as_str()
                    .unwrap()
                    .contains("Windows native shell")
            );

            // Unsupported version falls back to 2025-03-26; string request ID is echoed verbatim.
            client
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": "init-fallback-str",
                    "method": "initialize",
                    "params": { "protocolVersion": "2099-01-01", "capabilities": {} }
                }))
                .await;
            let fallback_init = client.wait_for_response(&json!("init-fallback-str")).await;
            assert_eq!(fallback_init["id"], json!("init-fallback-str"));
            assert_eq!(
                fallback_init["result"]["protocolVersion"],
                json!("2025-03-26")
            );

            // notifications/initialized & ping.
            client
                .send_json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
                .await;
            let ping = client.request("ping", json!({})).await;
            assert_eq!(ping["result"], json!({}));

            // tools/list: 11 inline closed tools, 0 $ref, 0 outputSchema, 3 alwaysLoad.
            let listed = client.request("tools/list", json!({})).await;
            let tools = listed["result"]["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 7);
            let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
            names.sort_unstable();
            let mut expected = TOOL_NAMES.to_vec();
            expected.sort_unstable();
            assert_eq!(names, expected);

            let mut eager: Vec<&str> = tools
                .iter()
                .filter(|t| t["_meta"]["anthropic/alwaysLoad"] == Value::Bool(true))
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            eager.sort_unstable();
            assert_eq!(eager, vec!["exec", "exec_batch", "log_read"]);

            for tool in tools {
                let schema_text = serde_json::to_string(&tool["inputSchema"]).unwrap();
                assert!(!schema_text.contains("\"$ref\""));
                assert!(!schema_text.contains("\"$defs\""));
                assert!(tool.get("outputSchema").is_none());
                assert_eq!(
                    tool["inputSchema"]["additionalProperties"],
                    Value::Bool(false)
                );
            }

            // prompts/list & prompts/get.
            let plist = client.request("prompts/list", json!({})).await;
            assert_eq!(
                plist["result"]["prompts"][0]["name"],
                json!("agyrs-shell-guide")
            );
            let pget = client
                .request("prompts/get", json!({ "name": "agyrs-shell-guide" }))
                .await;
            let guide = pget["result"]["messages"][0]["content"]["text"]
                .as_str()
                .unwrap();
            assert!(guide.starts_with("# agyrs-shell"));
            for tool_name in TOOL_NAMES {
                assert!(
                    guide.contains(&format!("`{tool_name}`")),
                    "guide missing {tool_name}"
                );
            }

            // Unknown prompt -> -32602.
            let bad_prompt = client
                .request("prompts/get", json!({ "name": "no-such-prompt" }))
                .await;
            assert_eq!(bad_prompt["error"]["code"], json!(-32602));

            // Unknown method -> -32601.
            let unknown = client.request("foo/bar", json!({})).await;
            assert_eq!(unknown["error"]["code"], json!(-32601));

            // Malformed top-level params -> -32602.
            let bad_params = client
                .request(
                    "tools/call",
                    json!({ "name": "exec", "arguments": "not-an-object" }),
                )
                .await;
            assert_eq!(bad_params["error"]["code"], json!(-32602));

            // Parse error -> -32700.
            client.send_raw("{broken json").await;
            let parse_err = client.wait_for_response(&Value::Null).await;
            assert_eq!(parse_err["error"]["code"], json!(-32700));

            drop(client);
        },
    )
    .await;
}

#[tokio::test]
async fn strict_parameter_validation_rejects_invalid_inputs_with_is_error_and_32602() {
    run_in_memory_session(
        McpSessionConfig::default(),
        |mut client, _session| async move {
            let _ = client
                .request(
                    "initialize",
                    json!({ "protocolVersion": "2025-03-26", "capabilities": {} }),
                )
                .await;

            let over_stdin = "中".repeat(349_526); // > 1 MiB UTF-8
            let cases: Vec<(&str, Value, &str)> = vec![
                (
                    "exec",
                    json!({ "command": "true", "unknown_flag": true }),
                    "unknown_flag",
                ),
                (
                    "exec",
                    json!({ "command": "true", "run_in_background": true }),
                    "run_in_background",
                ),
                (
                    "exec",
                    json!({ "command": "cat", "stdin": over_stdin }),
                    "1 MiB",
                ),
                (
                    "exec",
                    json!({ "command": "true", "timeout_ms": 999 }),
                    "timeout_ms",
                ),
                (
                    "exec",
                    json!({ "command": "true", "timeout_ms": 3_600_001 }),
                    "timeout_ms",
                ),
                (
                    "exec",
                    json!({ "command": "true", "options": { "context_lines": 21 } }),
                    "context_lines",
                ),
                (
                    "job_start",
                    json!({ "command": "true", "foreground_wait_ms": 100 }),
                    "foreground_wait_ms",
                ),
                (
                    "job_start",
                    json!({ "command": "true", "options": { "tail_lines": 5 } }),
                    "tail_lines",
                ),
                (
                    "log_read",
                    json!({ "job_id": "j1", "options": { "output_encoding": "auto" } }),
                    "output_encoding",
                ),
                (
                    "job_wait",
                    json!({ "job_id": "j1", "ready": { "text": "ok", "wait_ms": 5 } }),
                    "wait_ms",
                ),
                (
                    "job_wait",
                    json!({ "job_id": "j1", "search_resume": { "offset_bytes": 0 } }),
                    "search_resume",
                ),
                ("doctor", json!({}), "not found"),
                ("wsl_doctor", json!({}), "not found"),
                ("port_listeners", json!({}), "not found"),
                ("file_locks", json!({}), "not found"),
                ("unknown_tool", json!({}), "not found"),
            ];

            for (tool, args, expected_substr) in cases {
                let res = client.call_tool(tool, args).await;
                assert_eq!(
                    res["isError"],
                    Value::Bool(true),
                    "{tool} should return isError: true"
                );
                assert!(
                    res.get("structuredContent").is_none(),
                    "{tool} invalid params must omit structuredContent"
                );
                let text = res["content"][0]["text"].as_str().unwrap();
                assert!(text.contains("-32602"), "{tool} missing -32602: {text}");
                assert!(
                    text.contains(expected_substr),
                    "{tool} error should mention {expected_substr}: {text}"
                );
            }

            // Merged stderr job must reject reading stderr via log_read.
            let started = client
            .call_tool_json(
                "job_start",
                json!({ "command": "printf merged_err >&2", "options": { "merge_stderr": true } }),
            )
            .await;
            let job_id = started["job_id"].as_str().unwrap().to_string();
            let bad_stream = client
                .call_tool("log_read", json!({ "job_id": job_id, "stream": "stderr" }))
                .await;
            assert_eq!(bad_stream["isError"], Value::Bool(true));
            assert!(
                bad_stream["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("-32602")
            );
            let _ = client
                .call_tool_json("job_kill", json!({ "job_id": job_id, "discard": true }))
                .await;

            drop(client);
        },
    )
    .await;
}

#[cfg(windows)]
#[tokio::test]
async fn end_to_end_exec_batch_and_jobs() {
    run_in_memory_session(
        McpSessionConfig::default(),
        |mut client, _session| async move {
            let _ = client
                .request(
                    "initialize",
                    json!({ "protocolVersion": "2025-03-26", "capabilities": {} }),
                )
                .await;

            // 1. exec.
            let exec_res = client
                .call_tool_json(
                    "exec",
                    json!({
                        "command": "printf 'hello-mcp'",
                    }),
                )
                .await;
            assert_eq!(exec_res["exit_code"], json!(0));
            assert_eq!(exec_res["stdout"], json!("hello-mcp"));

            // 2. exec_batch.
            let batch = client
                .call_tool_json(
                    "exec_batch",
                    json!({
                        "commands": [
                            { "name": "first", "command": "printf one" },
                            { "name": "second", "command": "printf two" },
                        ],
                    }),
                )
                .await;
            assert_eq!(batch["ok"], json!(true));
            assert_eq!(batch["succeeded"], json!(2));
            assert_eq!(batch["results"][0]["stdout"], json!("one"));
            assert_eq!(batch["results"][1]["stdout"], json!("two"));

            // 3. job_start + log_read + job_wait + job_list + job_kill.
            let bg = client
                .call_tool_json(
                    "job_start",
                    json!({
                        "command": "printf 'BOOT_READY\\n'; sleep 10",
                        "ready": { "text": "BOOT_READY", "wait_ms": 10_000 },
                    }),
                )
                .await;
            assert_eq!(bg["wait_reason"], json!("matched"));
            let job_id = bg["job_id"].as_str().unwrap().to_string();

            let snap = client
                .call_tool_json("log_read", json!({ "job_id": job_id, "offset_bytes": 0 }))
                .await;
            assert!(snap["stdout"].as_str().unwrap().contains("BOOT_READY"));

            let list = client
                .call_tool_json("job_list", json!({ "status": "running" }))
                .await;
            assert!(
                list["jobs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|j| j["job_id"].as_str() == Some(job_id.as_str()))
            );

            let killed = client
                .call_tool_json("job_kill", json!({ "job_id": job_id, "discard": true }))
                .await;
            assert_eq!(killed["discarded"], json!(true));

            // Short background job observed to completion via job_wait.
            let quick = client
                .call_tool_json("job_start", json!({ "command": "printf 'DONE_WAIT'" }))
                .await;
            let quick_id = quick["job_id"].as_str().unwrap().to_string();
            let waited = client
                .call_tool_json("job_wait", json!({ "job_id": quick_id, "wait_ms": 10_000 }))
                .await;
            assert_eq!(waited["exit_code"], json!(0));
            assert_eq!(waited["stdout"], json!("DONE_WAIT"));

            drop(client);
        },
    )
    .await;
}

#[cfg(windows)]
#[tokio::test]
async fn notifications_cancelled_triggers_foreground_handoff() {
    run_in_memory_session(
        McpSessionConfig::default(),
        |mut client, _session| async move {
            let _ = client
                .request(
                    "initialize",
                    json!({ "protocolVersion": "2025-03-26", "capabilities": {} }),
                )
                .await;

            let marker =
                std::env::temp_dir().join(format!("gbm-cancel-marker-{}", uuid::Uuid::new_v4()));
            let marker_posix = marker.to_string_lossy().replace('\\', "/");

            // Launch a long exec request so we can observe handoff via job_list after cancel.
            let exec_req_id = 77u64;
            client
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": exec_req_id,
                    "method": "tools/call",
                    "params": {
                        "name": "exec",
                        "arguments": {
                            "command": format!("printf started > '{marker_posix}'; sleep 15"),
                        },
                    },
                }))
                .await;

            // Wait until Bash actually started running the command.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !marker.exists() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                marker.exists(),
                "command should have started before cancellation"
            );

            // Cancel the in-flight JSON-RPC request.
            client
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": exec_req_id, "reason": "client cancelled" },
                }))
                .await;

            // Poll job_list until the handed-off running job_id is visible.
            let mut handed_job_id: Option<String> = None;
            for _ in 0..80 {
                let list = client
                    .call_tool_json("job_list", json!({ "status": "running" }))
                    .await;
                if let Some(jid) = list["jobs"]
                    .as_array()
                    .and_then(|jobs| jobs.first())
                    .and_then(|j| j["job_id"].as_str())
                {
                    handed_job_id = Some(jid.to_string());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let jid =
                handed_job_id.expect("cancelled in-flight exec must hand off to a running job_id");

            let killed = client
                .call_tool_json("job_kill", json!({ "job_id": jid, "discard": true }))
                .await;
            assert_eq!(killed["discarded"], json!(true));
            let _ = std::fs::remove_file(&marker);

            drop(client);
        },
    )
    .await;
}

#[tokio::test]
async fn tool_filter_subsets_tools_list_overrides_eager_and_blocks_hidden_calls() {
    let cfg = McpSessionConfig {
        tool_filter: ToolFilter::parse(Some("exec,log_read"), Some("none")).unwrap(),
        ..McpSessionConfig::default()
    };
    run_in_memory_session(cfg, |mut client, _session| async move {
        let _ = client
            .request(
                "initialize",
                json!({ "protocolVersion": "2025-03-26", "capabilities": {} }),
            )
            .await;

        let listed = client.request("tools/list", json!({})).await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["exec", "log_read"]);
        assert!(tools.iter().all(|t| t.get("_meta").is_none()));

        // Calling a disabled tool returns -32602 Tool ... not found even though it exists in the binary.
        let hidden = client
            .call_tool("file_locks", json!({ "path": r"C:\demo.txt" }))
            .await;
        assert_eq!(hidden["isError"], Value::Bool(true));
        assert!(
            hidden["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("not found")
        );

        drop(client);
    })
    .await;
}

#[cfg(windows)]
#[tokio::test]
async fn reverse_roots_list_invalidation_and_progress_heartbeat() {
    let dir_a = canonical_temp_dir("gbm-mcp-root-a");
    let dir_b = canonical_temp_dir("gbm-mcp-root-b");
    let uri_a = format!("file:///{}", dir_a.to_string_lossy().replace('\\', "/"));
    let uri_b = format!("file:///{}", dir_b.to_string_lossy().replace('\\', "/"));
    let dir_a_str = dir_a.to_string_lossy().into_owned();
    let dir_b_str = dir_b.to_string_lossy().into_owned();

    run_in_memory_session(
        McpSessionConfig::default(),
        |mut client, _session| async move {
            // Advertise roots capability during initialize.
            let _ = client
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": "2025-03-26",
                        "capabilities": { "roots": { "listChanged": true } },
                    }),
                )
                .await;

            // Call exec without cwd and with _meta.progressToken; handle server's reverse roots/list request!
            let call1_id = 101u64;
            client
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": call1_id,
                    "method": "tools/call",
                    "params": {
                        "name": "exec",
                        "arguments": { "command": "cygpath -aw ." },
                        "_meta": { "progressToken": "prog-token-1" },
                    },
                }))
                .await;

            let mut progress_events = Vec::new();
            let mut roots_calls = 0usize;
            let call1_resp = loop {
                let frame = client.read_frame().await;
                if frame.get("method").and_then(Value::as_str) == Some("roots/list") {
                    roots_calls += 1;
                    let server_req_id = frame["id"].clone();
                    client
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "id": server_req_id,
                            "result": { "roots": [{ "uri": uri_a }] },
                        }))
                        .await;
                } else if frame.get("method").and_then(Value::as_str)
                    == Some("notifications/progress")
                {
                    progress_events.push(frame);
                } else if frame.get("id") == Some(&json!(call1_id)) {
                    break frame;
                }
            };
            assert_eq!(roots_calls, 1);
            let body1: Value =
                serde_json::from_str(call1_resp["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(body1["exit_code"], json!(0));
            assert!(
                body1["stdout"]
                    .as_str()
                    .unwrap()
                    .trim()
                    .eq_ignore_ascii_case(&dir_a_str),
                "expected dir_a, got {body1}"
            );
            assert!(
                progress_events.iter().any(|ev| {
                    ev["params"]["progressToken"] == json!("prog-token-1")
                        && ev["params"]["progress"].as_u64().is_some_and(|n| n >= 1)
                        && ev["params"]["message"]
                            .as_str()
                            .is_some_and(|m| m.starts_with("running"))
                }),
                "expected at least one running progress heartbeat: {progress_events:?}"
            );

            // Notify roots/list_changed -> next exec must re-query roots/list and use dir_b.
            client
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/roots/list_changed",
                }))
                .await;

            let call2_id = 102u64;
            client
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": call2_id,
                    "method": "tools/call",
                    "params": {
                        "name": "exec",
                        "arguments": { "command": "cygpath -aw ." },
                    },
                }))
                .await;

            let call2_resp = loop {
                let frame = client.read_frame().await;
                if frame.get("method").and_then(Value::as_str) == Some("roots/list") {
                    roots_calls += 1;
                    let server_req_id = frame["id"].clone();
                    client
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "id": server_req_id,
                            "result": { "roots": [{ "uri": uri_b }] },
                        }))
                        .await;
                } else if frame.get("id") == Some(&json!(call2_id)) {
                    break frame;
                }
            };
            assert_eq!(roots_calls, 2);
            let body2: Value =
                serde_json::from_str(call2_resp["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(body2["exit_code"], json!(0));
            assert!(
                body2["stdout"]
                    .as_str()
                    .unwrap()
                    .trim()
                    .eq_ignore_ascii_case(&dir_b_str),
                "expected dir_b after invalidation, got {body2}"
            );

            drop(client);
        },
    )
    .await;

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[cfg(windows)]
async fn exec_answering_roots(
    client: &mut TestClient,
    req_id: u64,
    reply_uri: &str,
    roots_calls: &mut usize,
) -> Value {
    client
        .send_json(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": {
                "name": "exec",
                "arguments": { "command": "cygpath -aw ." },
            },
        }))
        .await;
    let resp = loop {
        let frame = client.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("roots/list") {
            *roots_calls += 1;
            let server_req_id = frame["id"].clone();
            client
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": server_req_id,
                    "result": { "roots": [{ "uri": reply_uri }] },
                }))
                .await;
        } else if frame.get("id") == Some(&json!(req_id)) {
            break frame;
        }
    };
    serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn canonical_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let canon = std::fs::canonicalize(&dir).unwrap_or(dir);
    let text = canon.to_string_lossy();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
}

#[cfg(windows)]
#[tokio::test]
async fn roots_list_changed_capability_controls_workspace_cache_ttl() {
    let dir_a = canonical_temp_dir("gbm-mcp-ttl-a");
    let dir_b = canonical_temp_dir("gbm-mcp-ttl-b");
    let uri_a = format!("file:///{}", dir_a.to_string_lossy().replace('\\', "/"));
    let uri_b = format!("file:///{}", dir_b.to_string_lossy().replace('\\', "/"));
    let dir_a_str = dir_a.to_string_lossy().into_owned();
    let dir_b_str = dir_b.to_string_lossy().into_owned();

    // Case 1: `capabilities.roots.listChanged: true` keeps verified root cached past short TTL,
    // and `notifications/roots/list_changed` invalidates immediately.
    let uri_a1 = uri_a.clone();
    let uri_b1 = uri_b.clone();
    let dir_a1 = dir_a_str.clone();
    let dir_b1 = dir_b_str.clone();
    let cfg_lc = McpSessionConfig {
        workspace_ttl: Duration::from_millis(30),
        workspace_list_changed_ttl: Duration::from_secs(10),
        ..McpSessionConfig::default()
    };
    run_in_memory_session(cfg_lc, |mut client, _session| async move {
        let _ = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "roots": { "listChanged": true } },
                }),
            )
            .await;

        let mut roots_calls = 0usize;
        let body1 = exec_answering_roots(&mut client, 201, &uri_a1, &mut roots_calls).await;
        assert_eq!(roots_calls, 1);
        assert_eq!(body1["exit_code"], json!(0));
        assert!(
            body1["stdout"]
                .as_str()
                .unwrap()
                .trim()
                .eq_ignore_ascii_case(&dir_a1)
        );

        tokio::time::sleep(Duration::from_millis(60)).await;
        let body2 = exec_answering_roots(&mut client, 202, &uri_b1, &mut roots_calls).await;
        assert_eq!(
            roots_calls, 1,
            "listChanged: true must keep verified root cached past base TTL"
        );
        assert_eq!(body2["exit_code"], json!(0));
        assert!(
            body2["stdout"]
                .as_str()
                .unwrap()
                .trim()
                .eq_ignore_ascii_case(&dir_a1)
        );

        client
            .send_json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/roots/list_changed",
            }))
            .await;

        let body3 = exec_answering_roots(&mut client, 203, &uri_b1, &mut roots_calls).await;
        assert_eq!(
            roots_calls, 2,
            "notifications/roots/list_changed must invalidate immediately"
        );
        assert_eq!(body3["exit_code"], json!(0));
        assert!(
            body3["stdout"]
                .as_str()
                .unwrap()
                .trim()
                .eq_ignore_ascii_case(&dir_b1)
        );

        drop(client);
    })
    .await;

    // Case 2: `capabilities.roots: {}` (no `listChanged: true`) re-queries after base 30ms TTL.
    let cfg_plain = McpSessionConfig {
        workspace_ttl: Duration::from_millis(30),
        workspace_list_changed_ttl: Duration::from_secs(10),
        ..McpSessionConfig::default()
    };
    run_in_memory_session(cfg_plain, |mut client, _session| async move {
        let _ = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "roots": {} },
                }),
            )
            .await;

        let mut roots_calls = 0usize;
        let body1 = exec_answering_roots(&mut client, 301, &uri_a, &mut roots_calls).await;
        assert_eq!(roots_calls, 1);
        assert_eq!(body1["exit_code"], json!(0));
        assert!(
            body1["stdout"]
                .as_str()
                .unwrap()
                .trim()
                .eq_ignore_ascii_case(&dir_a_str)
        );

        tokio::time::sleep(Duration::from_millis(60)).await;
        let body2 = exec_answering_roots(&mut client, 302, &uri_b, &mut roots_calls).await;
        assert_eq!(roots_calls, 2);
        assert_eq!(body2["exit_code"], json!(0));
        assert!(
            body2["stdout"]
                .as_str()
                .unwrap()
                .trim()
                .eq_ignore_ascii_case(&dir_b_str)
        );

        drop(client);
    })
    .await;

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[cfg(windows)]
#[tokio::test]
async fn resources_expose_embedded_skill_and_bounded_session_logs_with_strict_error_codes() {
    use crate::exec::Runtime;
    use crate::jobs::RetainedLogRegistration;
    use crate::output::{ChannelConfig, OutputChannel, StreamEncoding};
    use crate::shared::limits::MAX_RESOURCE_LOG_BYTES;
    use crate::shared::tools::EMBEDDED_SKILL_MD;
    use sha2::{Digest, Sha256};

    run_in_memory_session(
        McpSessionConfig::default(),
        |mut client, session| async move {
            let init = client
                .request(
                    "initialize",
                    json!({ "protocolVersion": "2025-11-25", "capabilities": {} }),
                )
                .await;
            assert_eq!(
                init["result"]["capabilities"]["resources"],
                json!({ "subscribe": false, "listChanged": false })
            );

            // 1. resources/templates/list advertises bounded session log template.
            let tmpl = client.request("resources/templates/list", json!({})).await;
            let templates = tmpl["result"]["resourceTemplates"].as_array().unwrap();
            assert_eq!(templates.len(), 1);
            assert_eq!(
                templates[0]["uriTemplate"],
                json!("agyrs-shell://logs/{id}")
            );
            assert_eq!(templates[0]["mimeType"], json!("text/plain"));

            // 2. resources/list includes embedded SKILL.md with exact byte size and SHA-256.
            let expected_sha: String = Sha256::digest(EMBEDDED_SKILL_MD.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let list0 = client.request("resources/list", json!({})).await;
            let res0 = list0["result"]["resources"].as_array().unwrap();
            let skill_entry = res0
                .iter()
                .find(|r| r["uri"] == json!("skill://agyrs-shell/SKILL.md"))
                .expect("static skill resource must be listed");
            assert_eq!(skill_entry["mimeType"], json!("text/markdown"));
            assert_eq!(skill_entry["size"], json!(EMBEDDED_SKILL_MD.len()));
            assert_eq!(skill_entry["_meta"]["sha256"], json!(expected_sha));

            // 3. resources/read reads exact SKILL.md text.
            let skill_read = client
                .request(
                    "resources/read",
                    json!({ "uri": "skill://agyrs-shell/SKILL.md" }),
                )
                .await;
            assert_eq!(
                skill_read["result"]["contents"][0]["uri"],
                json!("skill://agyrs-shell/SKILL.md")
            );
            assert_eq!(
                skill_read["result"]["contents"][0]["mimeType"],
                json!("text/markdown")
            );
            assert_eq!(
                skill_read["result"]["contents"][0]["text"],
                json!(EMBEDDED_SKILL_MD)
            );

            // 4. Execute a real background job producing both stdout and stderr, wait until finished.
            let started = client
                .call_tool_json(
                    "job_start",
                    json!({
                        "command": "printf 'ALPHA-0123456789\\n'; printf 'ERR-LINE\\n' >&2"
                    }),
                )
                .await;
            let job_id = started["job_id"].as_str().unwrap().to_string();
            let waited = client
                .call_tool_json("job_wait", json!({ "job_id": job_id, "wait_ms": 10_000 }))
                .await;
            assert_eq!(waited["exit_code"], json!(0));

            let job_uri = format!("agyrs-shell://logs/{job_id}");
            let list1 = client.request("resources/list", json!({})).await;
            let res1 = list1["result"]["resources"].as_array().unwrap();
            assert!(
                res1.iter()
                    .all(|r| r["uri"] == json!("skill://agyrs-shell/SKILL.md")),
                "resources/list must not enumerate session log handles across workspaces: {res1:?}"
            );

            // Read default (both), stdout slice, and stderr stream.
            let read_both = client
                .request("resources/read", json!({ "uri": job_uri }))
                .await;
            let both_text = read_both["result"]["contents"][0]["text"].as_str().unwrap();
            assert!(both_text.contains("=== stdout ==="), "both={both_text}");
            assert!(both_text.contains("ALPHA-0123456789"), "both={both_text}");
            assert!(both_text.contains("=== stderr ==="), "both={both_text}");
            assert!(both_text.contains("ERR-LINE"), "both={both_text}");

            let slice_uri = format!("agyrs-shell://logs/{job_id}?stream=stdout&offset=6&limit=10");
            let read_slice = client
                .request("resources/read", json!({ "uri": slice_uri }))
                .await;
            assert_eq!(
                read_slice["result"]["contents"][0]["text"],
                json!("0123456789")
            );

            let err_uri = format!("agyrs-shell://logs/{job_id}?stream=stderr");
            let read_err = client
                .request("resources/read", json!({ "uri": err_uri }))
                .await;
            assert_eq!(
                read_err["result"]["contents"][0]["text"],
                json!("ERR-LINE\n")
            );

            // 5. Default read caps to configured preview budget (safe for inline context),
            //    while explicit `?limit=` can still request up to MAX_RESOURCE_LOG_BYTES.
            let big_out = OutputChannel::with_config(ChannelConfig {
                encoding: StreamEncoding::Auto,
                strip_ansi: true,
                memory_cap: MAX_RESOURCE_LOG_BYTES + 128 * 1024,
                spill_cap: 0,
                ..ChannelConfig::default()
            });
            let block = vec![b'Z'; 64 * 1024];
            for _ in 0..18 {
                big_out.push(&block);
            }
            big_out.finish();
            let big_log = session
                .execution()
                .jobs()
                .register_log(RetainedLogRegistration {
                    audit_id: None,
                    runtime: Runtime::Bash,
                    cwd: r"D:\agyrs".to_string(),
                    merge_stderr: true,
                    stdout: big_out,
                    stderr: OutputChannel::new(StreamEncoding::Auto, true),
                    exit_code: 0,
                    failed: false,
                    timed_out: false,
                    killed_by: None,
                });
            let big_uri = format!("agyrs-shell://logs/{}", big_log.log_id);
            let expected_default_cap = crate::shared::settings::configured_preview_bytes();
            let read_big = client
                .request("resources/read", json!({ "uri": big_uri }))
                .await;
            let big_text = read_big["result"]["contents"][0]["text"].as_str().unwrap();
            assert!(
                big_text.len() <= expected_default_cap,
                "expected default read <= {expected_default_cap} bytes, got {}",
                big_text.len()
            );
            assert!(big_text.contains("truncated"), "missing truncation notice");
            assert!(big_text.contains("log_read"), "missing log_read hint");

            let explicit_max_uri = format!(
                "agyrs-shell://logs/{}?limit={MAX_RESOURCE_LOG_BYTES}",
                big_log.log_id
            );
            let read_explicit = client
                .request("resources/read", json!({ "uri": explicit_max_uri }))
                .await;
            let explicit_text = read_explicit["result"]["contents"][0]["text"]
                .as_str()
                .unwrap();
            assert!(
                explicit_text.len() > expected_default_cap
                    && explicit_text.len() <= MAX_RESOURCE_LOG_BYTES,
                "expected explicit max read in ({expected_default_cap}, {MAX_RESOURCE_LOG_BYTES}], got {}",
                explicit_text.len()
            );
            assert!(
                explicit_text.contains("truncated") && explicit_text.contains("log_read"),
                "missing truncation notice on explicit max read"
            );

            // Explicit large `?limit=` (> NOTICE_RESERVE_BYTES) also attaches a truncation notice,
            // and `?tail=1` reads the end of the stream within the requested budget.
            let explicit_16k_uri = format!("agyrs-shell://logs/{}?limit=16384", big_log.log_id);
            let read_16k = client
                .request("resources/read", json!({ "uri": explicit_16k_uri }))
                .await;
            let text_16k = read_16k["result"]["contents"][0]["text"].as_str().unwrap();
            assert!(text_16k.len() <= 16_384);
            assert!(
                text_16k.contains("truncated") && text_16k.contains("log_read"),
                "expected truncation notice on explicit ?limit=16384"
            );

            let tail_uri = format!("agyrs-shell://logs/{job_id}?stream=stdout&tail=1&limit=11");
            let read_tail = client
                .request("resources/read", json!({ "uri": tail_uri }))
                .await;
            assert_eq!(
                read_tail["result"]["contents"][0]["text"],
                json!("0123456789\n")
            );

            let big_tail_uri = format!("agyrs-shell://logs/{}?tail=true&limit=1024", big_log.log_id);
            let read_big_tail = client
                .request("resources/read", json!({ "uri": big_tail_uri }))
                .await;
            let big_tail_text = read_big_tail["result"]["contents"][0]["text"]
                .as_str()
                .unwrap();
            assert!(big_tail_text.len() <= 1_024);
            assert!(big_tail_text.contains("truncated tail"));

            // 6. Invalid params (-32602): missing uri, invalid query values / unknown keys.
            let missing_uri = client.request("resources/read", json!({})).await;
            assert_eq!(missing_uri["error"]["code"], json!(-32602));

            for bad_query in [
                format!("agyrs-shell://logs/{job_id}?limit=0"),
                format!("agyrs-shell://logs/{job_id}?limit=notanumber"),
                format!("agyrs-shell://logs/{job_id}?offset=-1"),
                format!("agyrs-shell://logs/{job_id}?stream=bogus"),
                format!("agyrs-shell://logs/{job_id}?tail=maybe"),
                format!("agyrs-shell://logs/{job_id}?tail=1&offset=4"),
                format!("agyrs-shell://logs/{job_id}?unknown_key=1"),
            ] {
                let resp = client
                    .request("resources/read", json!({ "uri": bad_query }))
                    .await;
                assert_eq!(
                    resp["error"]["code"],
                    json!(-32602),
                    "expected -32602 for {bad_query}, got {resp}"
                );
            }

            // 7. Unknown / traversal / arbitrary disk URIs -> -32002 Resource not found.
            for forbidden_uri in [
                "file:///C:/Windows/win.ini",
                "agyrs-shell://logs/no-such-id",
                "agyrs-shell://logs/../secret",
                "agyrs-shell://logs/sub/path",
                r"agyrs-shell://logs/sub\path",
                "agyrs-shell://logs/",
                "skill://other/SKILL.md",
                "unknown://anything",
            ] {
                let resp = client
                    .request("resources/read", json!({ "uri": forbidden_uri }))
                    .await;
                assert_eq!(
                    resp["error"]["code"],
                    json!(-32002),
                    "expected -32002 for {forbidden_uri}, got {resp}"
                );
            }

            drop(client);
        },
    )
    .await;
}

#[tokio::test]
async fn mcp_2026_07_28_discover_stateless_caching_and_workspace_no_roots() {
    use agyrs_core::mcp_proto::{
        DEFAULT_CACHE_TTL_MS, JSONRPC_UNSUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION_2026,
    };

    let ws = canonical_temp_dir("agyrs-shell-2026-ws");
    let ws_str = ws.to_string_lossy().into_owned();
    let cfg = McpSessionConfig {
        default_workspace: Some(ws.clone()),
        ..McpSessionConfig::default()
    };

    run_in_memory_session(cfg, |mut client, _session| async move {
        // 1. server/discover returns 2026-07-28 DiscoverResult with resultType, _meta.serverInfo, and public cache hints.
        let disc = client
            .request(
                "server/discover",
                json!({
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION_2026,
                        "io.modelcontextprotocol/clientInfo": { "name": "test-2026", "version": "1.0" }
                    }
                }),
            )
            .await;
        assert_eq!(disc["result"]["resultType"], "complete");
        assert_eq!(
            disc["result"]["supportedVersions"],
            json!([PROTOCOL_VERSION_2026])
        );
        assert_eq!(
            disc["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "agyrs-shell"
        );
        assert_eq!(disc["result"]["ttlMs"], json!(DEFAULT_CACHE_TTL_MS));
        assert_eq!(disc["result"]["cacheScope"], "public");

        // 2. tools/list, prompts/list, resources/templates/list -> public cache; resources/list -> private ttlMs=0.
        let tools_resp = client.request("tools/list", json!({})).await;
        assert_eq!(tools_resp["result"]["resultType"], "complete");
        assert_eq!(tools_resp["result"]["cacheScope"], "public");
        assert_eq!(tools_resp["result"]["ttlMs"], json!(DEFAULT_CACHE_TTL_MS));

        let prompts_resp = client.request("prompts/list", json!({})).await;
        assert_eq!(prompts_resp["result"]["resultType"], "complete");
        assert_eq!(prompts_resp["result"]["cacheScope"], "public");

        let res_list = client.request("resources/list", json!({})).await;
        assert_eq!(res_list["result"]["resultType"], "complete");
        assert_eq!(res_list["result"]["cacheScope"], "private");
        assert_eq!(res_list["result"]["ttlMs"], json!(0));

        let skill_read = client
            .request(
                "resources/read",
                json!({ "uri": "skill://agyrs-shell/SKILL.md" }),
            )
            .await;
        assert_eq!(skill_read["result"]["resultType"], "complete");
        assert_eq!(skill_read["result"]["cacheScope"], "public");

        // 3. Unsupported version in _meta returns -32022 with supported & requested data.
        let unsup = client
            .request(
                "tools/list",
                json!({
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2099-01-01"
                    }
                }),
            )
            .await;
        assert_eq!(
            unsup["error"]["code"],
            json!(JSONRPC_UNSUPPORTED_PROTOCOL_VERSION)
        );
        assert_eq!(unsup["error"]["data"]["requested"], "2099-01-01");
        assert!(
            unsup["error"]["data"]["supported"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| v == PROTOCOL_VERSION_2026))
        );

        // 4. Static --workspace resolves without ever emitting server->client roots/list.
        let call_resp = client
            .request(
                "tools/call",
                json!({
                    "name": "exec",
                    "arguments": { "command": "cygpath -aw ." }
                }),
            )
            .await;
        assert_eq!(call_resp["result"]["resultType"], "complete");
        let body: Value =
            serde_json::from_str(call_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert!(
            body["stdout"]
                .as_str()
                .is_some_and(|c| c.trim().eq_ignore_ascii_case(&ws_str)),
            "expected static --workspace `{ws_str}`, got {body}"
        );

        drop(client);
    })
    .await;

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn filtered_tool_profile_routes_instructions_and_exec_hints_to_cli() {
    let filter = ToolFilter::parse(
        Some("exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill"),
        Some("exec"),
    )
    .unwrap();
    let cfg = McpSessionConfig {
        tool_filter: filter,
        default_workspace: Some(std::env::temp_dir()),
        ..McpSessionConfig::default()
    };

    run_in_memory_session(cfg, |mut client, _session| async move {
        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "1" },
                }),
            )
            .await;
        let instructions = init["result"]["instructions"].as_str().unwrap_or("");
        assert!(
            instructions.contains("agyrs doctor|wsl-doctor|port-listeners|file-locks --json"),
            "filtered handshake instructions must point to reachable CLI diagnostics: {instructions}"
        );

        let call_resp = client
            .request(
                "tools/call",
                json!({
                    "name": "exec",
                    "arguments": {
                        "shell": "pwsh",
                        "command": "[Console]::Error.WriteLine('Error: EBUSY: resource busy'); exit 1",
                        "cwd": std::env::temp_dir().to_string_lossy().into_owned(),
                    }
                }),
            )
            .await;
        let body: Value =
            serde_json::from_str(call_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let hint = body["hint"].as_str().unwrap_or("");
        assert!(
            hint.contains("agyrs file-locks FILE --json"),
            "exec failure hint must route to reachable CLI when file_locks MCP tool is hidden: {body}"
        );
        assert!(!hint.contains("Use file_locks"));
        drop(client);
    })
    .await;
}

#[cfg(windows)]
#[tokio::test]
async fn modern_2026_enforces_require_cwd_and_never_emits_roots_list_across_stateless_and_relative_cwd()
 {
    use crate::mcp::PROTOCOL_VERSION_2026;

    let dir_roots = canonical_temp_dir("gbm-2026-roots");
    let dir_def = canonical_temp_dir("gbm-2026-def");
    let dir_exp = canonical_temp_dir("gbm-2026-exp");
    let uri_roots = format!("file:///{}", dir_roots.to_string_lossy().replace('\\', "/"));

    // Helper: send a tools/call and fail immediately if the server ever emits `roots/list`.
    async fn call_tool_forbid_roots(client: &mut TestClient, req_id: u64, params: Value) -> Value {
        client
            .send_json(&json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "tools/call",
                "params": params,
            }))
            .await;
        loop {
            let frame = client.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("roots/list") {
                panic!("2026-07-28 request must NEVER issue roots/list: {frame}");
            }
            if frame.get("id") == Some(&json!(req_id)) {
                return frame;
            }
        }
    }

    // Phase A: 2025 initialize WITH capabilities.roots, followed by stateless 2026-07-28 `_meta`
    // requests (without calling `server/discover`). Must enforce CWD_REQUIRED and never emit roots/list.
    let dir_roots_str = dir_roots.to_string_lossy().into_owned();
    let dir_def_str = dir_def.to_string_lossy().into_owned();
    let uri_roots_a = uri_roots.clone();
    run_in_memory_session(
        McpSessionConfig::default(),
        move |mut client, session| async move {
            let _init = client
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": "2025-03-26",
                        "capabilities": { "roots": {} },
                        "clientInfo": { "name": "test-mixed", "version": "1" },
                    }),
                )
                .await;
            session
                .workspace()
                .set_fallback_env_for_test(Some(String::new()), Some(true));

            let meta_2026 = json!({ "io.modelcontextprotocol/protocolVersion": "2026-07-28" });

            // 1. exec omitted cwd -> CWD_REQUIRED, zero roots/list.
            let r1 = call_tool_forbid_roots(
                &mut client,
                201,
                json!({
                    "name": "exec",
                    "arguments": { "command": "echo hi" },
                    "_meta": meta_2026,
                }),
            )
            .await;
            let b1: Value =
                serde_json::from_str(r1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(b1["error_code"], "CWD_REQUIRED", "omitted cwd: {b1}");

            // 2. exec relative cwd -> CWD_REQUIRED, zero roots/list.
            let r2 = call_tool_forbid_roots(
                &mut client,
                202,
                json!({
                    "name": "exec",
                    "arguments": { "command": "echo hi", "cwd": "sub/dir" },
                    "_meta": meta_2026,
                }),
            )
            .await;
            let b2: Value =
                serde_json::from_str(r2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(b2["error_code"], "CWD_REQUIRED", "relative cwd: {b2}");

            // 3. job_start omitted cwd -> CWD_REQUIRED, zero roots/list.
            let r3 = call_tool_forbid_roots(
                &mut client,
                203,
                json!({
                    "name": "job_start",
                    "arguments": { "command": "echo hi" },
                    "_meta": meta_2026,
                }),
            )
            .await;
            let b3: Value =
                serde_json::from_str(r3["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(b3["error_code"], "CWD_REQUIRED", "job_start omitted: {b3}");

            // 4. exec_batch with absolute top-level cwd + relative per-item cwd -> item CWD_REQUIRED, zero roots/list.
            let r4 = call_tool_forbid_roots(
                &mut client,
                204,
                json!({
                    "name": "exec_batch",
                    "arguments": {
                        "cwd": dir_roots_str,
                        "commands": [
                            { "name": "rel-item", "command": "echo hi", "cwd": "nested/rel" }
                        ],
                    },
                    "_meta": meta_2026,
                }),
            )
            .await;
            let b4: Value =
                serde_json::from_str(r4["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(
                b4["results"][0]["error_code"], "CWD_REQUIRED",
                "batch relative item cwd: {b4}"
            );

            // 6. A subsequent 2025-era request on the SAME session still uses roots/list normally.
            let mut roots_calls = 0usize;
            let body_2025 =
                exec_answering_roots(&mut client, 206, &uri_roots_a, &mut roots_calls).await;
            assert_eq!(roots_calls, 1, "2025 request must still query roots/list");
            assert_eq!(body_2025["exit_code"], 0);

            drop(client);
        },
    )
    .await;

    // Phase B: `server/discover` 2026-07-28 session with AGYRS_SHELL_REQUIRE_CWD=1 and
    // AGYRS_SHELL_DEFAULT_CWD fallback + warning deduplication.
    let dir_def_b = dir_def_str.clone();
    run_in_memory_session(
        McpSessionConfig::default(),
        move |mut client, session| async move {
            let disc = client
                .request(
                    "server/discover",
                    json!({
                        "_meta": {
                            "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION_2026
                        }
                    }),
                )
                .await;
            assert_eq!(
                disc["result"]["supportedVersions"],
                json!([PROTOCOL_VERSION_2026])
            );

            // B1: REQUIRE_CWD=1 without default -> CWD_REQUIRED.
            session
                .workspace()
                .set_fallback_env_for_test(Some(String::new()), Some(true));
            let r1 = call_tool_forbid_roots(
                &mut client,
                301,
                json!({
                    "name": "exec",
                    "arguments": { "command": "echo hi" },
                }),
            )
            .await;
            let b1: Value =
                serde_json::from_str(r1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(
                b1["error_code"], "CWD_REQUIRED",
                "discover require cwd: {b1}"
            );

            // B2: AGYRS_SHELL_DEFAULT_CWD set -> succeeds in fallback dir, first call warns, second deduplicates.
            session
                .workspace()
                .set_fallback_env_for_test(Some(dir_def_b.clone()), Some(true));
            let r2 = call_tool_forbid_roots(
                &mut client,
                302,
                json!({
                    "name": "exec",
                    "arguments": { "shell": "pwsh", "command": "(Get-Location).Path" },
                }),
            )
            .await;
            let b2: Value =
                serde_json::from_str(r2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(b2["exit_code"], 0, "default cwd exec failed: {b2}");
            assert!(
                b2["stdout"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case(&dir_def_b),
                "expected fallback default cwd {dir_def_b}, got {b2}"
            );
            assert!(
                b2["warnings"].as_array().is_some_and(|w| w
                    .iter()
                    .any(|x| x.as_str().unwrap_or("").contains("AGYRS_SHELL_DEFAULT_CWD"))),
                "first fallback call must emit AGYRS_SHELL_DEFAULT_CWD warning: {b2}"
            );

            let r3 = call_tool_forbid_roots(
                &mut client,
                303,
                json!({
                    "name": "exec",
                    "arguments": { "shell": "pwsh", "command": "(Get-Location).Path" },
                }),
            )
            .await;
            let b3: Value =
                serde_json::from_str(r3["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(b3["exit_code"], 0);
            assert!(
                b3.get("warnings").is_none()
                    || b3["warnings"].as_array().is_some_and(Vec::is_empty),
                "second fallback call must deduplicate warning: {b3}"
            );
            drop(client);
        },
    )
    .await;

    // Phase C: `--workspace` satisfies 2026-07-28 even with AGYRS_SHELL_REQUIRE_CWD=1.
    let dir_exp_str = dir_exp.to_string_lossy().into_owned();
    let cfg_exp = McpSessionConfig {
        default_workspace: Some(dir_exp.clone()),
        ..McpSessionConfig::default()
    };
    run_in_memory_session(cfg_exp, move |mut client, session| async move {
        let _ = client
            .request(
                "server/discover",
                json!({
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION_2026
                    }
                }),
            )
            .await;
        session
            .workspace()
            .set_fallback_env_for_test(Some(String::new()), Some(true));
        let r = call_tool_forbid_roots(
            &mut client,
            401,
            json!({
                "name": "exec",
                "arguments": { "shell": "pwsh", "command": "(Get-Location).Path" },
            }),
        )
        .await;
        let b: Value =
            serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(b["exit_code"], 0, "--workspace exec failed: {b}");
        assert!(
            b["stdout"]
                .as_str()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case(&dir_exp_str),
            "expected explicit workspace {dir_exp_str}, got {b}"
        );
        drop(client);
    })
    .await;

    let _ = std::fs::remove_dir_all(&dir_roots);
    let _ = std::fs::remove_dir_all(&dir_def);
    let _ = std::fs::remove_dir_all(&dir_exp);
}

#[cfg(windows)]
#[tokio::test]
async fn job_wait_verify_compact_compacts_exited_job_and_skips_running_job_via_mcp() {
    use crate::session::CompactCommandInput;

    struct JobWaitTestCompactor;
    impl BuildOutputCompactor for JobWaitTestCompactor {
        fn compact(&self, input: &CompactCommandInput<'_>) -> Option<String> {
            let line = input
                .stderr
                .lines()
                .find(|l| l.contains("ERR_ROOT"))
                .unwrap_or("OK");
            Some(format!("COMPACT(code={:?}): {line}", input.exit_code))
        }
    }

    let cfg = McpSessionConfig {
        output_compactor: Some(Arc::new(JobWaitTestCompactor)),
        ..McpSessionConfig::default()
    };
    run_in_memory_session(cfg, |mut client, _session| async move {
        let _ = client
            .request(
                "initialize",
                json!({ "protocolVersion": "2025-03-26", "capabilities": {} }),
            )
            .await;

        // 1. Exited job with `job_wait(verify_compact: true)` returns compacted verify_summary.
        let started = client
            .call_tool_json(
                "job_start",
                json!({
                    "command": "printf 'NOISE_LINE\\n'; printf 'ERR_ROOT: job_wait_mcp\\n' >&2; exit 2",
                }),
            )
            .await;
        let done_id = started["job_id"].as_str().unwrap().to_string();
        let waited = client
            .call_tool_json(
                "job_wait",
                json!({
                    "job_id": done_id,
                    "wait_ms": 10_000,
                    "verify_compact": true,
                }),
            )
            .await;
        assert_eq!(waited["status"], json!("exited"));
        assert!(waited.get("still_running").is_none() || waited["still_running"] == json!(false));
        assert_eq!(waited["exit_code"], json!(2));
        assert_eq!(
            waited["verify_summary"],
            json!("COMPACT(code=Some(2)): ERR_ROOT: job_wait_mcp")
        );
        assert!(waited.get("stdout").is_none());
        assert!(waited.get("stderr").is_none());
        assert!(waited["read_hint"].as_str().is_some());

        // 2. Running job with `job_wait(verify_compact: true)` skips compaction and keeps live output.
        let live_start = client
            .call_tool_json(
                "job_start",
                json!({
                    "command": "printf 'LIVE_WAIT_READY\\n'; sleep 10",
                    "ready": { "text": "LIVE_WAIT_READY", "wait_ms": 10_000 },
                }),
            )
            .await;
        assert_eq!(live_start["wait_reason"], json!("matched"));
        let live_id = live_start["job_id"].as_str().unwrap().to_string();

        let live_wait = client
            .call_tool_json(
                "job_wait",
                json!({
                    "job_id": live_id,
                    "wait_ms": 50,
                    "verify_compact": true,
                }),
            )
            .await;
        assert_eq!(live_wait["still_running"], json!(true));
        assert!(live_wait.get("verify_summary").is_none());
        assert!(
            live_wait["stdout"]
                .as_str()
                .unwrap_or("")
                .contains("LIVE_WAIT_READY"),
            "running job must preserve live stdout: {live_wait}"
        );

        let _ = client
            .call_tool_json("job_kill", json!({ "job_id": live_id, "discard": true }))
            .await;
        drop(client);
    })
    .await;
}
