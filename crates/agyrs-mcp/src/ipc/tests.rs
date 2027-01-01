use super::*;
use serde_json::json;
use tokio::io::BufReader;

#[test]
fn generates_unique_128bit_hex_tokens_and_compares_in_constant_time() {
    let t1 = generate_session_token();
    let t2 = generate_session_token();
    assert_eq!(t1.len(), 32);
    assert_eq!(t2.len(), 32);
    assert!(t1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert_ne!(t1, t2);
    assert!(constant_time_eq(&t1, &t1));
    assert!(!constant_time_eq(&t1, &t2));
    assert!(!constant_time_eq(&t1, "short"));
}

#[tokio::test]
async fn v4_1_cli_frames_are_accepted_by_the_resident_server() {
    use tokio::io::AsyncWriteExt;
    use tokio::sync::watch;
    let (_publish, roots) = watch::channel(Vec::new());
    let (client, host) = tokio::io::duplex(4096);
    use crate::protocol::{CodeTools, RegisteredTool};
    use std::sync::Arc;
    let read_tool = RegisteredTool {
        name: "read_slices".into(),
        definition: json!({"name":"read_slices"}),
        handler: Arc::new(|args, cwd, overrides| {
            Box::pin(async move {
                assert_eq!(args["slices"][0]["path"], "notes.txt");
                assert_eq!(cwd.as_deref(), Some(Path::new("C:/workspace")));
                assert_eq!(overrides.inline_max_bytes, Some(9800));
                assert_eq!(overrides.call_timeout_secs, Some(30));
                agyrs_core::ToolOutput::ok("historical frame dispatched")
            })
        }),
    };
    let task = tokio::spawn(server::handle_ipc_connection(
        host,
        Arc::new(CodeTools::new(vec![read_tool], false)),
        roots,
        std::sync::Arc::from("compat-fixture-token"),
        tokio_util::sync::CancellationToken::new(),
    ));
    let (read, mut write) = tokio::io::split(client);
    let mut read = tokio::io::BufReader::new(read);
    // Literal v4.1.0 CLI handshake and call lock the old field names and framing.
    write
        .write_all(
            br#"{"v":1,"op":"hello","tool":"read_slices","token":"compat-fixture-token"}
"#,
        )
        .await
        .unwrap();
    let ack = read_bounded_ndjson_line_buf(&mut read, 4096)
        .await
        .unwrap()
        .unwrap();
    let ack: Value = serde_json::from_str(&ack).unwrap();
    assert_eq!(ack["ok"], true);
    assert_eq!(ack["v"], 1);
    write.write_all(br#"{"v":1,"op":"call","tool":"read_slices","arguments":{"slices":[{"path":"notes.txt"}]},"cwd":"C:/workspace","max_bytes":9800,"timeout_secs":30}
"#).await.unwrap();
    let reply = read_bounded_ndjson_line_buf(&mut read, 4096)
        .await
        .unwrap()
        .unwrap();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["is_error"], false);
    assert_eq!(reply["text"], "historical frame dispatched");
    task.await.unwrap();
}
#[test]
fn discovery_record_round_trips_and_matches_deepest_root() {
    let rec = SessionDiscoveryRecord {
        version: IPC_PROTOCOL_VERSION,
        pid: 4242,
        endpoint: r"\\.\pipe\agyrs-ipc-test".to_string(),
        token: "0123456789abcdef0123456789abcdef".to_string(),
        roots: vec![],
        roots_verified: false,
        default_scopes: Vec::new(),
        sessions: Vec::new(),
        created_at_ms: 12345,
        process_creation_100ns: None,
        build_profile: Some("debug".to_string()),
    };
    let text = serde_json::to_string(&rec.to_json_value()).expect("serialize");
    let parsed = SessionDiscoveryRecord::from_json_str(&text).expect("parse");
    assert_eq!(parsed, rec);

    let root = std::env::temp_dir().join(format!("agyrs-ipc-match-{}", std::process::id()));
    let nested = root.join("packages").join("app");
    let _ = fs::create_dir_all(&nested);
    let d_root = match_root_specificity(&nested, &[root.to_string_lossy().into_owned()])
        .expect("matches parent root");
    let d_nested = match_root_specificity(
        &nested,
        &[
            root.to_string_lossy().into_owned(),
            nested.to_string_lossy().into_owned(),
        ],
    )
    .expect("matches nested root");
    assert!(d_nested > d_root);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn bounded_ndjson_reader_rejects_oversized_frames() {
    let mut ok_reader = BufReader::new(&b"{\"v\":1}\r\n"[..]);
    assert_eq!(
        read_bounded_ndjson_line_buf(&mut ok_reader, 64).await,
        Ok(Some("{\"v\":1}".to_string()))
    );

    let mut exact = BufReader::new(&b"1234\nnext"[..]);
    for expected in ["1234", "next"] {
        assert_eq!(
            read_bounded_ndjson_line_buf(&mut exact, 4).await,
            Ok(Some(expected.into()))
        );
    }
    assert_eq!(read_bounded_ndjson_line_buf(&mut exact, 4).await, Ok(None));

    let (mut writer, stream) = tokio::io::duplex(128);
    writer
        .write_all(&[b'a'; 65])
        .await
        .expect("write one byte over the limit");
    let mut bad_reader = BufReader::with_capacity(8, stream);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        read_bounded_ndjson_line_buf(&mut bad_reader, 64),
    )
    .await
    .expect("must reject before newline or EOF");
    assert_eq!(result, Err(FrameReadError::TooLarge));
}

fn short_ipc_test_base(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "ag-{tag}-{}-{}-{seq}",
        std::process::id(),
        now_unix_ms() % 100_000
    ))
}

#[tokio::test]
async fn live_ipc_roundtrip_auth_rejection_tool_filter_and_stale_cleanup() {
    use crate::ipc::client::try_forward_tool_in_dir;
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::{McpServer, RegisteredTool};
    use agyrs_core::ToolOutput;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let base = short_ipc_test_base("live");
    let ws = base.join("workspace");
    let ipc_dir = base.join("runtime");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let search_tool = RegisteredTool {
        name: "batch_search".to_string(),
        definition: json!({ "name": "batch_search", "inputSchema": { "type": "object" } }),
        handler: Arc::new(move |args, _root, overrides| {
            let hits = Arc::clone(&hits_clone);
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let pat = args["queries"][0]["pattern"].as_str().unwrap_or("missing");
                ToolOutput::ok(format!(
                    "IPC_HIT:{pat}:bytes={:?}",
                    overrides.inline_max_bytes
                ))
            })
        }),
    };

    let server = Arc::new(McpServer::new(vec![search_tool]));
    let handle = start_ipc_server_with_options(
        Arc::clone(&server),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: Some(vec![ws.clone()]),
            plugin_root: None,
            process_creation_100ns: None,
            ..Default::default()
        },
    )
    .await
    .expect("start ipc server");

    assert!(handle.discovery_path().is_file());
    assert!(!handle.endpoint().is_empty());
    assert_eq!(handle.token().len(), 32);

    // Plant a stale discovery file for a dead PID with higher root specificity so client
    // probes it first, reclaims it, and seamlessly falls through to the live server.
    let stale_path = ipc_dir.join("session-99999999.json");
    let stale_rec = SessionDiscoveryRecord {
        version: IPC_PROTOCOL_VERSION,
        pid: 99_999_999,
        endpoint: r"\\.\pipe\agyrs-ipc-dead-99999999-ffffffff".to_string(),
        token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        roots: vec![canonicalize_best_effort(&ws).to_string_lossy().into_owned()],
        roots_verified: true,
        default_scopes: Vec::new(),
        sessions: Vec::new(),
        created_at_ms: 1,
        process_creation_100ns: None,
        build_profile: None,
    };
    write_discovery_file_atomic(&stale_path, &stale_rec).expect("write stale record");
    assert!(stale_path.is_file());

    // 1. Valid discovery call hits live server and passes max_bytes override.
    let mut args = serde_json::Map::new();
    args.insert(
        "queries".to_string(),
        json!([{ "type": "text", "pattern": "needle" }]),
    );
    let out = try_forward_tool_in_dir("batch_search", &args, &ws, 12_345, 30, Some(&ipc_dir))
        .await
        .expect("live IPC hit");
    assert!(!out.is_error);
    assert_eq!(out.text, "IPC_HIT:needle:bytes=Some(12345)");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 2. Disabled tool (`quick_outline` not registered) returns None for silent fallback.
    let disabled =
        try_forward_tool_in_dir("quick_outline", &args, &ws, 9_800, 30, Some(&ipc_dir)).await;
    assert!(disabled.is_none());
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Session-only commands cannot use the stateless fallback. Tell the user
    // about the server's tool selection instead of asking them to start it.
    let scoped = serde_json::Map::from_iter([("session_id".into(), json!("review"))]);
    for tool in ["changes", "checkpoint"] {
        let out = try_forward_tool_in_dir(tool, &scoped, &ws, 9800, 30, Some(&ipc_dir))
            .await
            .expect("resident rejected this tool");
        assert!(
            out.is_error && out.text.contains(tool) && out.text.contains("--tools"),
            "{out:?}"
        );
    }

    // Legacy clients treat a negative hello as permission to run locally. Complete
    // authentication and reject the write at the call stage they already understand.
    let (legacy, host) = tokio::io::duplex(4096);
    let policy_host = server.code_tools();
    let token: Arc<str> = Arc::from(handle.token());
    let policy_task = tokio::spawn(server::handle_ipc_connection(
        host,
        policy_host,
        server.subscribe_roots(),
        token,
        tokio_util::sync::CancellationToken::new(),
    ));
    let (read, mut write) = tokio::io::split(legacy);
    let mut read = BufReader::new(read);
    for frame in [
        json!({"v": 1, "op":"hello","token":handle.token(),"tool":"apply_edits"}),
        json!({"v": 1, "op":"call","tool":"apply_edits","arguments":{}}),
    ] {
        write_ndjson_value(&mut write, &frame)
            .await
            .expect("write legacy frame");
        let line = read_bounded_ndjson_line_buf(&mut read, 4096)
            .await
            .expect("read legacy response")
            .expect("host reply");
        let response: Value = serde_json::from_str(&line).expect("valid response");
        if frame["op"] == "hello" {
            assert_eq!(response["ok"], true);
            assert_eq!(response["can_apply"], false);
        } else {
            assert_eq!(response["fallback"], false);
            assert!(
                response["error"]
                    .as_str()
                    .is_some_and(|s| s.contains("[effects: none]"))
            );
        }
    }
    policy_task.await.expect("policy exchange finished");

    // 3. Wrong token via direct connection gets fallback=true without executing tool.
    let (mut client_stream, server_stream) = tokio::io::duplex(4096);
    let srv_for_auth = Arc::clone(&server);
    let tok_for_auth: Arc<str> = Arc::from(handle.token());
    let auth_task = tokio::spawn(async move {
        server::handle_ipc_connection(
            server_stream,
            srv_for_auth.code_tools(),
            srv_for_auth.subscribe_roots(),
            tok_for_auth,
            tokio_util::sync::CancellationToken::new(),
        )
        .await;
    });
    write_ndjson_value(
        &mut client_stream,
        &json!({
            "v": IPC_PROTOCOL_VERSION,
            "op": "hello",
            "token": "00000000000000000000000000000000",
            "tool": "batch_search"
        }),
    )
    .await
    .expect("write bad hello");
    let mut reader = BufReader::new(client_stream);
    let reply = read_bounded_ndjson_line_buf(&mut reader, 4096)
        .await
        .expect("read auth reply")
        .expect("some reply");
    let reply_val: Value = serde_json::from_str(&reply).expect("json reply");
    assert_eq!(reply_val["ok"], json!(false));
    assert_eq!(reply_val["fallback"], json!(true));
    auth_task.await.expect("auth task done");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 4. Stale discovery file for dead PID is reclaimed when tried directly.
    let dead_only_dir = base.join("dead-only");
    fs::create_dir_all(&dead_only_dir).expect("mkdir dead-only");
    let dead_file = dead_only_dir.join("session-88888888.json");
    write_discovery_file_atomic(&dead_file, &stale_rec).expect("write dead file");
    let miss =
        try_forward_tool_in_dir("batch_search", &args, &ws, 9_800, 30, Some(&dead_only_dir)).await;
    assert!(miss.is_none());
    assert!(
        !dead_file.exists(),
        "dead discovery record must be lazily reclaimed"
    );

    // 5. Shutdown cleanly removes discovery file.
    let disc = handle.discovery_path().to_path_buf();
    handle.shutdown().await;
    assert!(!disc.exists(), "discovery file must be removed on shutdown");
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn stalled_ipc_peer_falls_back_within_handshake_budget() {
    use crate::ipc::client::try_forward_tool_in_dir;
    use tokio::time::Instant;

    let base = short_ipc_test_base("stall");
    let ws = base.join("workspace");
    let ipc_dir = base.join("runtime");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");

    // Spin up a peer that accepts a connection and never replies.
    let endpoint = {
        use tokio::net::windows::named_pipe::ServerOptions;
        let pipe = format!(
            r"\\.\pipe\agyrs-ipc-stall-{}-{}",
            std::process::id(),
            now_unix_ms()
        );
        let srv = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe)
            .expect("create stall pipe");
        tokio::spawn(async move {
            if srv.connect().await.is_ok() {
                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
            }
        });
        pipe
    };

    let rec = SessionDiscoveryRecord {
        version: IPC_PROTOCOL_VERSION,
        pid: std::process::id(),
        endpoint,
        token: "0123456789abcdef0123456789abcdef".to_string(),
        roots: vec![canonicalize_best_effort(&ws).to_string_lossy().into_owned()],
        roots_verified: true,
        default_scopes: Vec::new(),
        sessions: Vec::new(),
        created_at_ms: now_unix_ms(),
        process_creation_100ns: None,
        build_profile: None,
    };
    write_discovery_file_atomic(&ipc_dir.join("session-stall.json"), &rec)
        .expect("write stall record");

    let mut args = serde_json::Map::new();
    args.insert(
        "queries".to_string(),
        json!([{ "type": "text", "pattern": "x" }]),
    );
    let started = Instant::now();
    let res = try_forward_tool_in_dir("batch_search", &args, &ws, 9_800, 30, Some(&ipc_dir)).await;
    let elapsed = started.elapsed();
    assert!(res.is_none(), "stalled peer must fall back");
    assert!(
        elapsed < tokio::time::Duration::from_millis(500),
        "50 ms handshake fallback took too long: {elapsed:?}"
    );
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn shutdown_drains_inflight_ipc_tool_and_apply_edits_never_replays_on_protocol_error() {
    use crate::ipc::client::try_forward_tool_in_dir;
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::{McpServer, RegisteredTool};
    use agyrs_core::ToolOutput;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    let base = short_ipc_test_base("drain");
    let ws = base.join("workspace");
    let ipc_dir = base.join("runtime");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");

    let entered = Arc::new(Notify::new());
    let finished = Arc::new(AtomicBool::new(false));
    let entered_clone = Arc::clone(&entered);
    let finished_clone = Arc::clone(&finished);
    let slow_search = RegisteredTool {
        name: "batch_search".to_string(),
        definition: json!({ "name": "batch_search", "inputSchema": { "type": "object" } }),
        handler: Arc::new(move |_args, _root, _overrides| {
            let entered = Arc::clone(&entered_clone);
            let finished = Arc::clone(&finished_clone);
            Box::pin(async move {
                entered.notify_one();
                tokio::time::sleep(tokio::time::Duration::from_millis(120)).await;
                finished.store(true, Ordering::SeqCst);
                ToolOutput::ok("DRAINED_OK")
            })
        }),
    };

    let server = Arc::new(McpServer::new(vec![slow_search]));
    let handle = start_ipc_server_with_options(
        Arc::clone(&server),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: Some(vec![ws.clone()]),
            plugin_root: None,
            process_creation_100ns: None,
            ..Default::default()
        },
    )
    .await
    .expect("start ipc server");

    let ws_bg = ws.clone();
    let dir_bg = ipc_dir.clone();
    let client_task = tokio::spawn(async move {
        let mut args = serde_json::Map::new();
        args.insert(
            "queries".to_string(),
            json!([{ "type": "text", "pattern": "x" }]),
        );
        try_forward_tool_in_dir("batch_search", &args, &ws_bg, 9_800, 30, Some(&dir_bg)).await
    });

    entered.notified().await;
    // Shutdown while request is mid-flight must wait until the active call completes.
    handle.shutdown().await;
    assert!(
        finished.load(Ordering::SeqCst),
        "shutdown must drain in-flight IPC calls before returning"
    );
    let client_res = client_task
        .await
        .expect("client task joined")
        .expect("in-flight client received response");
    assert_eq!(client_res.text, "DRAINED_OK");

    // Verify non-idempotent `apply_edits` returns an explicit Handled error (never None
    // fallback) when the peer drops the connection mid-dispatch after handshake.
    let drop_dir = base.join("drop-rt");
    fs::create_dir_all(&drop_dir).expect("mkdir drop_dir");
    let drop_ep = {
        use tokio::net::windows::named_pipe::ServerOptions;
        let pipe = format!(
            r"\\.\pipe\agyrs-ipc-drop-{}-{}",
            std::process::id(),
            now_unix_ms()
        );
        let srv = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe)
            .expect("create drop pipe");
        tokio::spawn(async move {
            if srv.connect().await.is_ok() {
                let (r, mut w) = tokio::io::split(srv);
                let mut br = BufReader::new(r);
                let _ = read_bounded_ndjson_line_buf(&mut br, 4096).await;
                let _ = write_ndjson_value(&mut w, &json!({"v": 1, "ok": true})).await;
                let _ = read_bounded_ndjson_line_buf(&mut br, 4096).await;
                // Return explicit `fallback: false` protocol error.
                let _ = write_ndjson_value(
                    &mut w,
                    &json!({"v": 1, "ok": false, "fallback": false, "error": "strict protocol reject"}),
                )
                .await;
            }
        });
        pipe
    };
    let drop_rec = SessionDiscoveryRecord {
        version: IPC_PROTOCOL_VERSION,
        pid: std::process::id(),
        endpoint: drop_ep,
        token: "0123456789abcdef0123456789abcdef".to_string(),
        roots: vec![canonicalize_best_effort(&ws).to_string_lossy().into_owned()],
        roots_verified: true,
        default_scopes: Vec::new(),
        sessions: Vec::new(),
        created_at_ms: now_unix_ms(),
        process_creation_100ns: None,
        build_profile: None,
    };
    write_discovery_file_atomic(&drop_dir.join("session-drop.json"), &drop_rec)
        .expect("write drop rec");

    let mut apply_args = serde_json::Map::new();
    apply_args.insert("edits".to_string(), json!([]));
    let apply_res =
        try_forward_tool_in_dir("apply_edits", &apply_args, &ws, 9_800, 30, Some(&drop_dir))
            .await
            .expect("fallback=false must NOT silently fall back for apply_edits");
    assert!(apply_res.is_error);
    assert!(apply_res.text.contains("strict protocol reject"));

    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn ipc_server_advertises_default_workspace_root_without_roots_list() {
    use crate::ipc::client::try_forward_tool_in_dir;
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::{McpServer, RegisteredTool};
    use agyrs_core::ToolOutput;
    use std::sync::Arc;

    let base = short_ipc_test_base("default-root");
    let ws = base.join("workspace");
    let ipc_dir = base.join("runtime");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");

    let search_tool = RegisteredTool {
        name: "batch_search".to_string(),
        definition: json!({ "name": "batch_search", "inputSchema": { "type": "object" } }),
        handler: Arc::new(move |_args, _root, _overrides| {
            Box::pin(async move { ToolOutput::ok("DEFAULT_ROOT_IPC_HIT") })
        }),
    };

    let server = Arc::new(McpServer::new(vec![search_tool]).with_default_root(Some(ws.clone())));
    let handle = start_ipc_server_with_options(
        Arc::clone(&server),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: None,
            plugin_root: None,
            process_creation_100ns: None,
            ..Default::default()
        },
    )
    .await
    .expect("start ipc server with default workspace root");

    let raw_disc = fs::read_to_string(handle.discovery_path()).expect("read discovery file");
    let record = SessionDiscoveryRecord::from_json_str(&raw_disc).expect("parse discovery");
    let expected_root = canonicalize_best_effort(&ws).to_string_lossy().into_owned();
    assert!(
        record.roots.contains(&expected_root),
        "expected discovery roots {:?} to contain default workspace root {expected_root}",
        record.roots
    );

    let mut args = serde_json::Map::new();
    args.insert(
        "queries".to_string(),
        json!([{ "type": "text", "pattern": "needle" }]),
    );
    let out = try_forward_tool_in_dir("batch_search", &args, &ws, 9_800, 30, Some(&ipc_dir))
        .await
        .expect("CLI should immediately match IPC server via default workspace root");
    assert!(!out.is_error);
    assert_eq!(out.text, "DEFAULT_ROOT_IPC_HIT");

    handle.shutdown().await;
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn ipc_server_publishes_warmed_code_tool_roots_without_roots_list() {
    use crate::ipc::client::try_forward_tool_in_dir;
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::{McpServer, RegisteredTool, ToolCallOverrides};
    use agyrs_core::ToolOutput;
    use agyrs_core::paths::find_git_root;
    use std::sync::Arc;
    use tokio::time::{Duration, Instant};

    let base = short_ipc_test_base("warm-root");
    let ipc_dir = base.join("runtime");
    let repo1 = base.join("repo-one");
    let repo1_sub = repo1.join("src");
    let repo2 = base.join("repo-two");
    let repo2_sub = repo2.join("pkg");
    let repo2_file = repo2_sub.join("mod.rs");
    fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");
    fs::create_dir_all(repo1.join(".git")).expect("mkdir repo1 .git");
    fs::create_dir_all(&repo1_sub).expect("mkdir repo1_sub");
    fs::create_dir_all(repo2.join(".git")).expect("mkdir repo2 .git");
    fs::create_dir_all(&repo2_sub).expect("mkdir repo2_sub");
    fs::write(&repo2_file, "pub fn ok() {}\n").expect("write repo2 file");

    let search_tool = RegisteredTool {
        name: "batch_search".to_string(),
        definition: json!({ "name": "batch_search", "inputSchema": { "type": "object" } }),
        handler: Arc::new(|args, _root, _overrides| {
            Box::pin(async move {
                if args.get("fail") == Some(&json!(true)) {
                    ToolOutput::err("simulated failure")
                } else {
                    ToolOutput::ok("WARMED_SEARCH_IPC_HIT")
                }
            })
        }),
    };
    let outline_tool = RegisteredTool {
        name: "quick_outline".to_string(),
        definition: json!({ "name": "quick_outline", "inputSchema": { "type": "object" } }),
        handler: Arc::new(|_args, _root, _overrides| {
            Box::pin(async { ToolOutput::ok("WARMED_OUTLINE_IPC_HIT") })
        }),
    };

    // Simulate default plugin launch: no `--workspace`, no `initial_roots`, no `roots/list`,
    // and process cwd inside `plugin_root` so initial discovery roots start empty.
    let proc_cwd = std::env::current_dir().expect("process cwd");
    let plugin_guard = find_git_root(&proc_cwd).unwrap_or_else(|| proc_cwd.clone());
    let server = Arc::new(McpServer::new(vec![search_tool, outline_tool]));
    let handle = start_ipc_server_with_options(
        Arc::clone(&server),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: None,
            plugin_root: Some(plugin_guard),
            process_creation_100ns: None,
            ..Default::default()
        },
    )
    .await
    .expect("start ipc server without initial roots");

    let read_roots = || -> Vec<String> {
        let raw = fs::read_to_string(handle.discovery_path()).expect("read discovery");
        SessionDiscoveryRecord::from_json_str(&raw)
            .expect("parse discovery")
            .roots
    };
    assert!(
        read_roots().is_empty(),
        "expected empty initial discovery roots, got {:?}",
        read_roots()
    );

    let mut forward_search_args = serde_json::Map::new();
    forward_search_args.insert(
        "queries".to_string(),
        json!([{ "type": "text", "pattern": "needle" }]),
    );
    assert!(
        try_forward_tool_in_dir(
            "batch_search",
            &forward_search_args,
            &repo1_sub,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .is_none(),
        "unwarmed server with empty roots must not match before a tool call"
    );

    // Failed tool call and unsafe `plugin_root` call must never be advertised.
    let mut fail_args = serde_json::Map::new();
    fail_args.insert("cwd".to_string(), json!(repo1_sub));
    fail_args.insert("fail".to_string(), json!(true));
    let fail_out = server
        .code_tools()
        .call(
            "batch_search",
            fail_args,
            None,
            ToolCallOverrides::default(),
        )
        .await
        .expect("call registered");
    assert!(fail_out.is_error);

    let mut unsafe_args = serde_json::Map::new();
    unsafe_args.insert("cwd".to_string(), json!(proc_cwd));
    let unsafe_out = server
        .code_tools()
        .call(
            "batch_search",
            unsafe_args,
            None,
            ToolCallOverrides::default(),
        )
        .await
        .expect("call registered");
    assert!(!unsafe_out.is_error);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        read_roots().is_empty(),
        "failed or unsafe plugin_root calls must not populate discovery roots: {:?}",
        read_roots()
    );

    // 1. Successful tool call with explicit absolute `cwd` under `repo1/src` publishes `repo1` root.
    let mut warm1_args = serde_json::Map::new();
    warm1_args.insert("cwd".to_string(), json!(repo1_sub));
    warm1_args.insert(
        "queries".to_string(),
        json!([{ "type": "text", "pattern": "needle" }]),
    );
    let warm1_out = server
        .code_tools()
        .call(
            "batch_search",
            warm1_args,
            None,
            ToolCallOverrides::default(),
        )
        .await
        .expect("warm1 call");
    assert!(!warm1_out.is_error);

    let expected_repo1 = canonicalize_best_effort(&repo1)
        .to_string_lossy()
        .into_owned();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !read_roots().contains(&expected_repo1) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let roots_after_1 = read_roots();
    assert_eq!(
        roots_after_1,
        vec![expected_repo1.clone()],
        "expected discovery roots to publish canonical git root of repo1"
    );

    let hit1 = try_forward_tool_in_dir(
        "batch_search",
        &forward_search_args,
        &repo1_sub,
        9_800,
        30,
        Some(&ipc_dir),
    )
    .await
    .expect("CLI should match IPC session via warmed repo1 root");
    assert!(!hit1.is_error);
    assert_eq!(hit1.text, "WARMED_SEARCH_IPC_HIT");

    // 2. Successful tool call omitting `cwd` with absolute file path publishes `repo2` root too.
    let mut warm2_args = serde_json::Map::new();
    warm2_args.insert("paths".to_string(), json!([repo2_file]));
    let warm2_out = server
        .code_tools()
        .call(
            "quick_outline",
            warm2_args.clone(),
            None,
            ToolCallOverrides::default(),
        )
        .await
        .expect("warm2 call");
    assert!(!warm2_out.is_error);

    let expected_repo2 = canonicalize_best_effort(&repo2)
        .to_string_lossy()
        .into_owned();
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while !read_roots().contains(&expected_repo2) && Instant::now() < deadline2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(read_roots(), vec![expected_repo1, expected_repo2]);

    let hit2 = try_forward_tool_in_dir(
        "quick_outline",
        &warm2_args,
        &repo2_sub,
        9_800,
        30,
        Some(&ipc_dir),
    )
    .await
    .expect("CLI should match IPC session via warmed repo2 root");
    assert!(!hit2.is_error);
    assert_eq!(hit2.text, "WARMED_OUTLINE_IPC_HIT");

    handle.shutdown().await;
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn explicit_cwd_warming_syncs_session_roots_synchronously_for_cli_discovery() {
    use crate::ipc::client::try_forward_tool_in_dir;
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::{McpServer, ToolCallOverrides};
    use crate::tools::register_tools_with_mode;
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::Arc;

    let base = short_ipc_test_base("sync-cwd");
    let ipc_dir = base.join("runtime");
    let default_ws = base.join("mcp-home");
    let warmed_repo = base.join("warmed-repo");
    let warmed_sub = warmed_repo.join("src");
    fs::create_dir_all(&ipc_dir).expect("mkdir ipc_dir");
    fs::create_dir_all(&default_ws).expect("mkdir default_ws");
    fs::create_dir_all(warmed_repo.join(".git")).expect("mkdir warmed .git");
    fs::create_dir_all(&warmed_sub).expect("mkdir warmed src");
    fs::write(
        warmed_sub.join("lib.rs"),
        "pub fn ipc_sync_needle_marker() -> usize { 42 }\n",
    )
    .expect("write lib.rs");

    let tools = register_tools_with_mode(None, false, None);
    let server = Arc::new(
        McpServer::new(tools)
            .with_workspace_root_sync(true)
            .with_default_root(Some(default_ws.clone())),
    );
    let handle = start_ipc_server_with_options(
        Arc::clone(&server),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: Some(vec![default_ws.clone()]),
            plugin_root: None,
            process_creation_100ns: None,
            ..Default::default()
        },
    )
    .await
    .expect("start ipc server");

    let read_roots = || -> Vec<String> {
        let raw = fs::read_to_string(handle.discovery_path()).expect("read discovery");
        SessionDiscoveryRecord::from_json_str(&raw)
            .expect("parse discovery")
            .roots
    };
    let expected_warmed = canonicalize_best_effort(&warmed_repo)
        .to_string_lossy()
        .into_owned();
    assert!(
        !read_roots().contains(&expected_warmed),
        "unwarmed repo must not appear before tool call"
    );

    let mut search_args = serde_json::Map::new();
    search_args.insert(
        "queries".to_string(),
        json!([{ "type": "text", "pattern": "ipc_sync_needle_marker" }]),
    );
    assert!(
        try_forward_tool_in_dir(
            "batch_search",
            &search_args,
            &warmed_sub,
            9_800,
            30,
            Some(&ipc_dir),
        )
        .await
        .is_none(),
        "CLI must miss IPC before explicit-cwd warming"
    );

    // Warm the non-default repo via explicit `cwd` on `batch_search`.
    let mut warm_args = search_args.clone();
    warm_args.insert("cwd".to_string(), json!(warmed_sub));
    let warm_out = server
        .code_tools()
        .call(
            "batch_search",
            warm_args,
            Some(default_ws.clone()),
            ToolCallOverrides::default(),
        )
        .await
        .expect("warm batch_search");
    assert!(!warm_out.is_error, "warm call failed: {}", warm_out.text);

    // Immediately (with zero sleep!) verify both WorkspaceEngine::tracked_roots() and
    // session-<pid>.json contain the warmed repo root, and CLI discovery hits directly.
    let tracked = WorkspaceEngine::global().tracked_roots();
    let expected_warmed_path = canonicalize_best_effort(&warmed_repo);
    assert!(
        tracked.iter().any(|p| p == &expected_warmed_path),
        "WorkspaceEngine::tracked_roots() should include warmed repo: {tracked:?}"
    );
    let synced_roots = read_roots();
    assert!(
        synced_roots.contains(&expected_warmed),
        "session discovery roots must synchronously include warmed repo: {synced_roots:?}"
    );

    let hit = try_forward_tool_in_dir(
        "batch_search",
        &search_args,
        &warmed_sub,
        9_800,
        30,
        Some(&ipc_dir),
    )
    .await
    .expect("CLI discovery must immediately hit IPC server after explicit-cwd warming");
    assert!(!hit.is_error);
    assert!(hit.text.contains("ipc_sync_needle_marker"));

    handle.shutdown().await;
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn invalidate_paths_frame_validates_junction_subdir_rejects_outside_and_handles_over_30_paths()
 {
    use crate::ipc::server::{
        IpcServerOptions, handle_ipc_connection, start_ipc_server_with_options,
    };
    use crate::protocol::McpServer;
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use std::sync::Arc;

    let base = short_ipc_test_base("inv-frames");
    let ipc_dir = base.join("rt");
    let ws = base.join("ws");
    let ext = base.join("external_junc_target");
    let outside = base.join("outside");
    fs::create_dir_all(&ipc_dir).expect("mkdir rt");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&ext).expect("mkdir ext");
    fs::create_dir_all(&outside).expect("mkdir outside");

    let junc_dir = ws.join("junc_sub");
    {
        let out = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&junc_dir)
            .arg(&ext)
            .output()
            .expect("spawn mklink /J");
        assert!(out.status.success(), "mklink /J failed");
    }

    let junc_file = junc_dir.join("mod.rs");
    fs::write(&junc_file, "pub fn junc_v1() {}\n").expect("write junc mod.rs");
    fs::write(outside.join("secret.txt"), "secret\n").expect("write outside");

    let mut many_files = Vec::new();
    for i in 0..45 {
        let p = ws.join(format!("batch_{i:02}.rs"));
        fs::write(&p, format!("pub fn b_{i:02}() {{}}\n")).expect("write batch file");
        many_files.push(p);
    }

    let server = Arc::new(McpServer::new(vec![]));
    let handle = start_ipc_server_with_options(
        Arc::clone(&server),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir),
            initial_roots: Some(vec![ws.clone()]),
            plugin_root: None,
            process_creation_100ns: None,
            ..Default::default()
        },
    )
    .await
    .expect("start ipc");

    let send_frame = |frame: Value| {
        let srv = Arc::clone(&server);
        let tok: Arc<str> = Arc::from(handle.token());
        async move {
            let (mut client, host) = tokio::io::duplex(64 * 1024);
            let task = tokio::spawn(handle_ipc_connection(
                host,
                srv.code_tools(),
                srv.subscribe_roots(),
                tok,
                tokio_util::sync::CancellationToken::new(),
            ));
            write_ndjson_value(&mut client, &frame)
                .await
                .expect("write frame");
            let mut reader = BufReader::new(client);
            let line = read_bounded_ndjson_line_buf(&mut reader, 16 * 1024)
                .await
                .expect("read reply")
                .expect("reply line");
            task.await.expect("handler finished");
            serde_json::from_str::<Value>(&line).expect("json reply")
        }
    };

    // 1. Junction subdir inside repo is accepted and invalidates AST cache.
    let canon_junc_file = canonicalize_best_effort(&junc_file);
    let fp_junc = FileFingerprint::from_path(&junc_file).expect("stat junc");
    let ast_cache = WorkspaceEngine::global().ast_cache();
    ast_cache.put_outline_canonical(
        &canon_junc_file,
        fp_junc,
        Arc::from("pub fn junc_v1() {}\n"),
        Arc::from([]),
    );
    assert!(
        ast_cache
            .get_outline_canonical(&canon_junc_file, fp_junc)
            .is_some()
    );

    let r_junc = send_frame(json!({
        "v": IPC_PROTOCOL_VERSION,
        "op": INVALIDATE_PATHS_OP,
        "token": handle.token(),
        "cwd": ws,
        "paths": ["junc_sub/mod.rs"],
    }))
    .await;
    assert_eq!(r_junc["ok"], json!(true), "junction reply: {r_junc}");
    assert!(
        ast_cache
            .get_outline_canonical(&canon_junc_file, fp_junc)
            .is_none(),
        "AST cache for file under junction subdir must be invalidated"
    );

    // 2. Outside-cwd and junction-parent escape paths remain strictly rejected.
    for bad in ["../outside/secret.txt", "junc_sub/../outside/secret.txt"] {
        let r_bad = send_frame(json!({
            "v": IPC_PROTOCOL_VERSION,
            "op": INVALIDATE_PATHS_OP,
            "token": handle.token(),
            "cwd": ws,
            "paths": [bad],
        }))
        .await;
        assert_eq!(r_bad["ok"], json!(false), "expected reject for {bad}");
        assert_eq!(r_bad["error"], json!("Path outside cwd"), "{r_bad}");
    }

    // 3. >30 paths in a single frame must invalidate the tail instead of rejecting/dropping.
    let tail_path = canonicalize_best_effort(&many_files[44]);
    let fp_tail = FileFingerprint::from_path(&tail_path).expect("stat tail");
    ast_cache.put_outline_canonical(
        &tail_path,
        fp_tail,
        Arc::from("pub fn b_44() {}\n"),
        Arc::from([]),
    );
    let rels: Vec<String> = (0..45).map(|i| format!("batch_{i:02}.rs")).collect();
    let r_many = send_frame(json!({
        "v": IPC_PROTOCOL_VERSION,
        "op": INVALIDATE_PATHS_OP,
        "token": handle.token(),
        "cwd": ws,
        "paths": rels,
    }))
    .await;
    assert_eq!(r_many["ok"], json!(true), "45-path reply: {r_many}");
    assert!(
        ast_cache
            .get_outline_canonical(&tail_path, fp_tail)
            .is_none(),
        "tail path #44 (>30) must be invalidated"
    );

    handle.shutdown().await;
    let _ = fs::remove_dir(&junc_dir);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn ipc_disabled_from_result_fails_closed_on_invalid_env() {
    assert!(!ipc_disabled_from_result(Ok(None)));
    assert!(!ipc_disabled_from_result(Ok(Some(false))));
    assert!(ipc_disabled_from_result(Ok(Some(true))));
    assert!(ipc_disabled_from_result(Err("bad".into())));
}

#[tokio::test]
async fn ipc_forwards_demoted_cli_only_code_tools_absent_from_mcp_tools_list() {
    use crate::ipc::client::try_forward_tool_in_dir;
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_for_tools};
    use crate::protocol::CodeTools;
    use crate::tools::{register_ipc_only_tools, register_tools_with_mode};
    use serde_json::{Map, json};
    use std::collections::HashSet;
    use std::sync::Arc;
    use tokio::sync::watch;

    let base = short_ipc_test_base("demoted-ipc");
    let ipc_dir = base.join("rt");
    let ws = base.join("ws");
    fs::create_dir_all(&ipc_dir).expect("mkdir rt");
    fs::create_dir_all(ws.join("src")).expect("mkdir ws/src");
    fs::write(
        ws.join("src/a.ts"),
        "import { b } from './b';\nexport const a = b + 1;\n",
    )
    .expect("write a.ts");
    fs::write(ws.join("src/b.ts"), "export const b = 1;\n").expect("write b.ts");
    let _ = fs::write(ws.join("src/c.ts"), "export const c = 2;\n");
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&ws)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.name", "Tester"]);
    run_git(&["config", "user.email", "tester@example.com"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);
    fs::write(
        ws.join("src/b.ts"),
        "export const b = 2;\nexport const extra = 3;\n",
    )
    .expect("modify b.ts");

    let only_search = HashSet::from(["batch_search".to_string()]);
    let tools = Arc::new(
        CodeTools::new(
            register_tools_with_mode(Some(&only_search), false, None),
            true,
        )
        .with_ipc_only_tools(register_ipc_only_tools(None)),
    );
    assert!(!tools.has_tool("dep_graph"));
    assert!(!tools.has_tool("diff_impact"));
    assert!(!tools.has_tool("affected_tests"));
    assert!(!tools.has_tool("symbol_refs"));
    assert!(!tools.has_tool("pack_context"));
    assert!(tools.has_ipc_tool("dep_graph"));
    assert!(tools.has_ipc_tool("diff_impact"));
    assert!(tools.has_ipc_tool("affected_tests"));
    assert!(tools.has_ipc_tool("symbol_refs"));
    assert!(tools.has_ipc_tool("pack_context"));

    let (_tx, roots_rx) = watch::channel(vec![ws.clone()]);
    let handle = start_ipc_server_for_tools(
        Arc::clone(&tools),
        roots_rx,
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: Some(vec![ws.clone()]),
            plugin_root: None,
            process_creation_100ns: None,
            ..Default::default()
        },
    )
    .await
    .expect("start ipc server");

    let dg_args: Map<String, Value> = json!({ "paths": ["src/a.ts"], "direction": "deps" })
        .as_object()
        .expect("obj")
        .clone();
    let dg_out = try_forward_tool_in_dir("dep_graph", &dg_args, &ws, 9_800, 30, Some(&ipc_dir))
        .await
        .expect("dep_graph must hit IPC instead of falling back");
    assert!(!dg_out.is_error, "{}", dg_out.text);
    assert!(dg_out.text.contains("src/b.ts"), "{}", dg_out.text);

    let di_args: Map<String, Value> = json!({ "base": "HEAD", "with_callers": false })
        .as_object()
        .expect("obj")
        .clone();
    let di_out = try_forward_tool_in_dir("diff_impact", &di_args, &ws, 9_800, 30, Some(&ipc_dir))
        .await
        .expect("diff_impact must hit IPC instead of falling back");
    assert!(!di_out.is_error, "{}", di_out.text);
    assert!(
        di_out.text.contains("src/b.ts") && di_out.text.contains("extra"),
        "unexpected IPC diff_impact output: {}",
        di_out.text
    );

    let at_args: Map<String, Value> = json!({ "paths": ["src/b.ts"] })
        .as_object()
        .expect("obj")
        .clone();
    let at_out =
        try_forward_tool_in_dir("affected_tests", &at_args, &ws, 9_800, 30, Some(&ipc_dir))
            .await
            .expect("affected_tests must hit IPC instead of falling back");
    assert!(!at_out.is_error, "{}", at_out.text);
    assert!(
        at_out.text.contains("Suggested Checks"),
        "unexpected IPC affected_tests output: {}",
        at_out.text
    );

    let sr_args: Map<String, Value> = json!({ "symbol": "b", "def_file": "src/b.ts" })
        .as_object()
        .expect("obj")
        .clone();
    let sr_out = try_forward_tool_in_dir("symbol_refs", &sr_args, &ws, 9_800, 30, Some(&ipc_dir))
        .await
        .expect("symbol_refs must hit IPC instead of falling back");
    assert!(!sr_out.is_error, "{}", sr_out.text);
    assert!(
        sr_out.text.contains("src/a.ts"),
        "unexpected IPC symbol_refs output: {}",
        sr_out.text
    );

    let pk_args: Map<String, Value> =
        json!({ "paths": ["src/a.ts"], "from_deps": 1, "compress": "deps" })
            .as_object()
            .expect("obj")
            .clone();
    let pk_out = try_forward_tool_in_dir("pack_context", &pk_args, &ws, 9_800, 30, Some(&ipc_dir))
        .await
        .expect("pack_context must hit IPC instead of falling back");
    assert!(!pk_out.is_error, "{}", pk_out.text);
    assert!(
        pk_out.text.contains("src/b.ts"),
        "unexpected IPC pack_context output: {}",
        pk_out.text
    );

    handle.shutdown().await;
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn discovery_scan_orders_newest_first_and_sweeps_over_64_stale_files() {
    use crate::ipc::client::{DiscoveryPurpose, collect_candidates_with};

    let base = short_ipc_test_base("sweep64");
    let ipc_dir = base.join("rt");
    let ws = base.join("ws");
    fs::create_dir_all(&ipc_dir).expect("mkdir rt");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let ws_str = canonicalize_best_effort(&ws).to_string_lossy().into_owned();

    // Create 80 stale files with older mtime and PIDs sorted alphabetically around the live PID.
    let now = now_unix_ms();
    let old_time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    for i in 0..80u32 {
        let pid = 10_000 + i;
        let p = ipc_dir.join(format!("session-{pid}.json"));
        let rec = SessionDiscoveryRecord {
            version: IPC_PROTOCOL_VERSION,
            pid,
            endpoint: format!(r"\\.\pipe\agyrs-ipc-dead-{pid}"),
            token: format!("{pid:032x}"),
            roots: vec![ws_str.clone()],
            roots_verified: true,
            default_scopes: Vec::new(),
            sessions: Vec::new(),
            created_at_ms: now.saturating_sub(100_000),
            process_creation_100ns: None,
            build_profile: None,
        };
        write_discovery_file_atomic(&p, &rec).expect("write stale");
        let file = fs::File::options().write(true).open(&p).expect("open");
        let _ = file.set_modified(old_time);
    }

    // Write a live session whose PID sorts lexicographically late (session-99999.json)
    // with a newer mtime.
    let live_pid = 99_999u32;
    let live_path = ipc_dir.join(format!("session-{live_pid}.json"));
    let live_rec = SessionDiscoveryRecord {
        version: IPC_PROTOCOL_VERSION,
        pid: live_pid,
        endpoint: format!(r"\\.\pipe\agyrs-ipc-live-{live_pid}"),
        token: format!("{live_pid:032x}"),
        roots: vec![ws_str],
        roots_verified: true,
        default_scopes: Vec::new(),
        sessions: Vec::new(),
        created_at_ms: now.saturating_sub(50_000),
        process_creation_100ns: Some(4242),
        build_profile: None,
    };
    write_discovery_file_atomic(&live_path, &live_rec).expect("write live");

    // 1. Even with no OS liveness hook, newest-first mtime ordering surfaces live_pid first.
    let ordered = collect_candidates_with(&ws, Some(&ipc_dir), None, DiscoveryPurpose::Routing);
    assert!(
        !ordered.is_empty(),
        "newest-first scan should find live record"
    );
    assert_eq!(ordered[0].pid, Some(live_pid));

    // 2. With a liveness hook reporting only live_pid alive, dead records are skipped &
    //    reclaimed rather than consuming the 64-file cap, even if the live file had old mtime.
    let file = fs::File::options()
        .write(true)
        .open(&live_path)
        .expect("open live");
    let _ = file.set_modified(old_time - std::time::Duration::from_secs(60));
    let checker = |pid: u32, _: u64, _: Option<u64>| pid == live_pid;
    let filtered = collect_candidates_with(
        &ws,
        Some(&ipc_dir),
        Some(&checker),
        DiscoveryPurpose::Routing,
    );
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].pid, Some(live_pid));
    assert!(live_path.is_file(), "live discovery file must remain");
    assert!(
        !ipc_dir.join("session-10000.json").is_file(),
        "stale discovery file should have been reclaimed"
    );

    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn build_profile_isolates_tool_forwarding_while_keeping_cross_profile_invalidation() {
    use crate::ipc::client::{notify_external_writes_in_dir, try_forward_tool_in_dir};
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::{McpServer, RegisteredTool};
    use agyrs_core::ToolOutput;
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;

    let base = short_ipc_test_base("profile-iso");
    let ws = base.join("ws");
    let ipc_dir = base.join("rt");
    let other_only_dir = base.join("rt-other");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&ipc_dir).expect("mkdir rt");
    fs::create_dir_all(&other_only_dir).expect("mkdir rt-other");
    let file_a = ws.join("a.txt");
    fs::write(&file_a, "v1\n").expect("write a");
    let ws_str = canonicalize_best_effort(&ws).to_string_lossy().into_owned();
    let foreign_profile = if current_ipc_build_profile() == "release" {
        "debug"
    } else {
        "release"
    };

    let search_tool = RegisteredTool {
        name: "batch_search".to_string(),
        definition: json!({ "name": "batch_search", "inputSchema": { "type": "object" } }),
        handler: Arc::new(|_args, _root, _overrides| {
            Box::pin(async { ToolOutput::ok("PROFILE_MATCHED_HIT") })
        }),
    };
    let server = Arc::new(McpServer::new(vec![search_tool]));
    let handle = start_ipc_server_with_options(
        Arc::clone(&server),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: Some(vec![ws.clone()]),
            plugin_root: None,
            process_creation_100ns: None,
            ..Default::default()
        },
    )
    .await
    .expect("start ipc server");

    let disc_raw = fs::read_to_string(handle.discovery_path()).expect("read discovery");
    let disc_rec = SessionDiscoveryRecord::from_json_str(&disc_raw).expect("parse discovery");
    assert_eq!(
        disc_rec.build_profile.as_deref(),
        Some(current_ipc_build_profile())
    );

    // Plant 4 newer foreign-profile candidates so only pre-take filtering avoids candidate cap starvation.
    let now = now_unix_ms();
    for i in 0..4u32 {
        let foreign_rec = SessionDiscoveryRecord {
            version: IPC_PROTOCOL_VERSION,
            pid: std::process::id(),
            endpoint: format!(r"\\.\pipe\agyrs-ipc-foreign-{}-{i}", std::process::id()),
            token: format!("{:032x}", 0x1000 + i),
            roots: vec![ws_str.clone()],
            roots_verified: true,
            default_scopes: Vec::new(),
            sessions: Vec::new(),
            created_at_ms: now.saturating_add(10_000 + u64::from(i)),
            process_creation_100ns: None,
            build_profile: Some(foreign_profile.to_string()),
        };
        write_discovery_file_atomic(
            &ipc_dir.join(format!("session-foreign-{i}.json")),
            &foreign_rec,
        )
        .expect("write foreign rec");
    }

    let mut args = serde_json::Map::new();
    args.insert(
        "queries".to_string(),
        json!([{ "type": "text", "pattern": "v1" }]),
    );
    let hit = try_forward_tool_in_dir("batch_search", &args, &ws, 9_800, 30, Some(&ipc_dir))
        .await
        .expect("same-profile server must still be reached past 4 foreign candidates");
    assert_eq!(hit.text, "PROFILE_MATCHED_HIT");

    // Direct handshake checks: mismatched profile gets ok=false, fallback=true; omitted profile remains allowed.
    for (hello_frame, expected_ok) in [
        (
            json!({
                "v": IPC_PROTOCOL_VERSION,
                "op": "hello",
                "token": handle.token(),
                "tool": "batch_search",
                "profile": foreign_profile,
            }),
            false,
        ),
        (
            json!({
                "v": IPC_PROTOCOL_VERSION,
                "op": "hello",
                "token": handle.token(),
                "tool": "batch_search",
            }),
            true,
        ),
    ] {
        let (client, host) = tokio::io::duplex(4096);
        let task = tokio::spawn(server::handle_ipc_connection(
            host,
            server.code_tools(),
            server.subscribe_roots(),
            Arc::from(handle.token()),
            tokio_util::sync::CancellationToken::new(),
        ));
        let (read_half, mut write_half) = tokio::io::split(client);
        let mut reader = BufReader::new(read_half);
        let payload = format!("{hello_frame}\n");
        write_half
            .write_all(payload.as_bytes())
            .await
            .expect("write hello");
        let line = read_bounded_ndjson_line_buf(&mut reader, 4096)
            .await
            .expect("read ack")
            .expect("ack line");
        let ack: Value = serde_json::from_str(&line).expect("json ack");
        assert_eq!(ack["ok"], json!(expected_ok), "{ack}");
        if !expected_ok {
            assert_eq!(ack["fallback"], json!(true), "{ack}");
        }
        drop(write_half);
        drop(reader);
        task.await.expect("connection task finished");
    }

    // Foreign-profile-only discovery skips tool forwarding, yet still receives InvalidatePaths.
    let mut foreign_live = disc_rec.clone();
    foreign_live.build_profile = Some(foreign_profile.to_string());
    write_discovery_file_atomic(
        &other_only_dir.join(format!("session-{}.json", std::process::id())),
        &foreign_live,
    )
    .expect("write foreign live record");

    assert!(
        try_forward_tool_in_dir("batch_search", &args, &ws, 9_800, 30, Some(&other_only_dir))
            .await
            .is_none(),
        "tool forwarding must fall back when only foreign-profile sessions exist"
    );

    let canon_a = canonicalize_best_effort(&file_a);
    let fp_a = FileFingerprint::from_path(&canon_a).expect("stat a");
    let ast_cache = WorkspaceEngine::global().ast_cache();
    ast_cache.put_outline_canonical(&canon_a, fp_a, Arc::from("v1\n"), Arc::from([]));
    assert!(ast_cache.get_outline_canonical(&canon_a, fp_a).is_some());

    notify_external_writes_in_dir(&ws, &[PathBuf::from("a.txt")], Some(&other_only_dir)).await;
    assert!(
        ast_cache.get_outline_canonical(&canon_a, fp_a).is_none(),
        "cross-profile InvalidatePaths must still clear resident AST cache"
    );

    handle.shutdown().await;
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn register_session_notifies_hook_and_forwards_analyze_over_ipc() {
    use crate::ipc::client::{notify_session_start_in_dir, try_forward_tool_in_dir};
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::McpServer;
    use crate::tools::register_tools_with_mode;
    use parking_lot::Mutex;
    use std::sync::Arc;

    let base = short_ipc_test_base("reg-analyze");
    let ws = base.join("ws");
    let ipc_dir = base.join("rt");
    fs::create_dir_all(ws.join("src")).expect("mkdir src");
    fs::create_dir_all(&ipc_dir).expect("mkdir rt");
    fs::write(
        ws.join("src/lib.rs"),
        "pub fn reg_target() -> usize { 7 }\npub fn caller() -> usize { reg_target() }\n",
    )
    .expect("write lib.rs");

    type RecordedSessions = Arc<Mutex<Vec<(Vec<PathBuf>, Option<String>)>>>;
    let recorded: RecordedSessions = Arc::new(Mutex::new(Vec::new()));
    let recorded_cb = Arc::clone(&recorded);

    let server = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
    let handle = start_ipc_server_with_options(
        Arc::clone(&server),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: Some(vec![]),
            on_session_registered: Some(Arc::new(move |roots, conv_id| {
                recorded_cb
                    .lock()
                    .push((roots.to_vec(), conv_id.map(str::to_string)));
            })),
            ..Default::default()
        },
    )
    .await
    .expect("start ipc server");

    notify_session_start_in_dir(
        std::slice::from_ref(&ws),
        Some("conv-reg-1"),
        Some(&ipc_dir),
    )
    .await;

    let seen = recorded.lock().clone();
    assert_eq!(
        seen.len(),
        1,
        "expected 1 RegisterSession callback: {seen:?}"
    );
    assert_eq!(seen[0].1.as_deref(), Some("conv-reg-1"));
    assert!(!seen[0].0.is_empty());
    assert!(
        !server.code_tools().active_workspace_roots().is_empty(),
        "RegisterSession must seed active workspace roots"
    );

    let mut analyze_args = serde_json::Map::new();
    analyze_args.insert("action".to_string(), json!("symbol_refs"));
    analyze_args.insert("symbol".to_string(), json!("reg_target"));
    let forwarded =
        try_forward_tool_in_dir("analyze", &analyze_args, &ws, 9_800, 30, Some(&ipc_dir))
            .await
            .expect("analyze should forward over IPC");
    assert!(!forwarded.is_error, "{}", forwarded.text);
    assert!(forwarded.text.contains("src/lib.rs"), "{}", forwarded.text);

    let tools = server.code_tools();
    let nested = ws.join("src");
    for (root, session) in [
        (&ws, "conv-reg-1"),
        (&nested, "nested"),
        (&ws, "conv-reg-2"),
    ] {
        notify_session_start_in_dir(std::slice::from_ref(root), Some(session), Some(&ipc_dir))
            .await;
    }
    let canonical = canonicalize_best_effort(&ws);
    let other = crate::protocol::CodeTools::new(Vec::new(), false);
    other.sessions().register_workspace_session(&ws, "other");
    assert_eq!(other.sessions().resolve(&canonical, None).unwrap(), "other");
    assert_eq!(
        tools
            .sessions()
            .resolve(&canonical.join("src"), None)
            .unwrap(),
        "nested"
    );
    assert_eq!(
        tools
            .sessions()
            .resolve(&canonical, Some("conv-reg-1"))
            .unwrap(),
        "conv-reg-1"
    );
    assert_eq!(tools.active_workspace_roots(), vec![canonical]);

    for (tool, args) in [
        (
            "apply_edits",
            json!({"edits":[{"path":"rejected.txt","create":"unbound"}]}),
        ),
        ("checkpoint", json!({"action":"rollback","target":"last"})),
    ] {
        let rejected = try_forward_tool_in_dir(
            tool,
            args.as_object().unwrap(),
            &ws,
            9800,
            30,
            Some(&ipc_dir),
        )
        .await
        .expect("must return a terminal rejection");
        assert!(
            rejected.is_error && rejected.text.contains("Ambiguous checkpoint session"),
            "{}",
            rejected.text
        );
        assert!(rejected.text.contains("session_id") && !rejected.text.contains("conv-reg-"));
        for hint in [
            "Registered session hashes",
            "full ID",
            "conversationId",
            "AGYRS_SESSION_ID",
        ] {
            assert!(rejected.text.contains(hint), "{}", rejected.text);
        }
    }
    assert!(!ws.join("rejected.txt").exists());

    handle.shutdown().await;
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn register_session_reaches_unverified_fallback_without_hijacking_verified() {
    use crate::ipc::client::notify_session_start_in_dir;
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::McpServer;
    use crate::tools::register_tools_with_mode;
    use parking_lot::Mutex;
    use std::sync::Arc;

    let base = short_ipc_test_base("unver-reg");
    let ws = base.join("ws");
    let decoy = base.join("decoy");
    let other = base.join("other");
    let ipc_dir = base.join("rt");
    let ipc_dir_ver = base.join("rt-ver");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&decoy).expect("mkdir decoy");
    fs::create_dir_all(&other).expect("mkdir other");
    fs::create_dir_all(&ipc_dir).expect("mkdir rt");
    fs::create_dir_all(&ipc_dir_ver).expect("mkdir rt-ver");

    let hits_unverified = Arc::new(Mutex::new(Vec::<Vec<PathBuf>>::new()));
    let hits_verified = Arc::new(Mutex::new(Vec::<Vec<PathBuf>>::new()));
    let hu = Arc::clone(&hits_unverified);
    let hv = Arc::clone(&hits_verified);

    let srv_unverified = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
    let handle_unverified = start_ipc_server_with_options(
        Arc::clone(&srv_unverified),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: None,
            on_session_registered: Some(Arc::new(move |roots, _| {
                hu.lock().push(roots.to_vec());
            })),
            ..Default::default()
        },
    )
    .await
    .expect("start unverified server");
    let unver_rec = SessionDiscoveryRecord::from_json_str(
        &fs::read_to_string(handle_unverified.discovery_path()).expect("read unverified"),
    )
    .expect("parse unverified");
    assert!(!unver_rec.roots_verified);

    let srv_verified = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
    let handle_verified = start_ipc_server_with_options(
        Arc::clone(&srv_verified),
        IpcServerOptions {
            runtime_dir: Some(ipc_dir_ver.clone()),
            initial_roots: Some(vec![other.clone()]),
            on_session_registered: Some(Arc::new(move |roots, _| {
                hv.lock().push(roots.to_vec());
            })),
            ..Default::default()
        },
    )
    .await
    .expect("start verified server");
    let ver_raw = fs::read_to_string(handle_verified.discovery_path()).expect("read verified");
    let ver_rec = SessionDiscoveryRecord::from_json_str(&ver_raw).expect("parse verified");
    assert!(ver_rec.roots_verified);
    write_discovery_file_atomic(&ipc_dir.join("session-verified-other.json"), &ver_rec)
        .expect("copy verified discovery into shared dir");

    notify_session_start_in_dir(std::slice::from_ref(&ws), Some("conv-u"), Some(&ipc_dir)).await;

    assert_eq!(hits_unverified.lock().len(), 1);
    assert!(
        hits_verified.lock().is_empty(),
        "verified server bound to another workspace must not be hijacked"
    );
    let updated_rec = SessionDiscoveryRecord::from_json_str(
        &fs::read_to_string(handle_unverified.discovery_path()).expect("re-read discovery"),
    )
    .expect("parse updated");
    assert!(updated_rec.roots_verified);

    // Verified server must also reject a subsequent cross-workspace RegisterSession frame.
    notify_session_start_in_dir(
        std::slice::from_ref(&other),
        Some("conv-cross"),
        Some(&ipc_dir),
    )
    .await;
    assert_eq!(
        hits_unverified.lock().len(),
        1,
        "already-claimed server must reject unrelated RegisterSession"
    );
    let after_cross = SessionDiscoveryRecord::from_json_str(
        &fs::read_to_string(handle_unverified.discovery_path()).expect("re-read discovery 2"),
    )
    .expect("parse after cross");
    let canon_other = canonicalize_best_effort(&other)
        .to_string_lossy()
        .into_owned();
    assert!(
        !after_cross
            .roots
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&canon_other)),
        "unrelated workspace must not pollute discovery active/tracked roots: {:?}",
        after_cross.roots
    );

    handle_verified.shutdown().await;
    handle_unverified.shutdown().await;
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn single_session_start_claims_at_most_one_unverified_fallback_server() {
    use crate::ipc::client::notify_session_start_in_dir;
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::McpServer;
    use crate::tools::register_tools_with_mode;
    use parking_lot::Mutex;
    use std::sync::Arc;

    let base = short_ipc_test_base("claim-one");
    let ws = base.join("ws");
    let ipc_dir = base.join("rt");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&ipc_dir).expect("mkdir rt");

    let hits_a = Arc::new(Mutex::new(0usize));
    let hits_b = Arc::new(Mutex::new(0usize));
    let ha = Arc::clone(&hits_a);
    let hb = Arc::clone(&hits_b);

    let srv_a = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
    let h_a = start_ipc_server_with_options(
        srv_a,
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: None,
            on_session_registered: Some(Arc::new(move |_, _| {
                *ha.lock() += 1;
            })),
            ..Default::default()
        },
    )
    .await
    .expect("start server A");

    // In-process servers share a PID, so preserve A's discovery record before
    // B publishes its own endpoint under the same filename.
    let record_a = ipc_dir.join("session-window-a.json");
    fs::copy(h_a.discovery_path(), &record_a).unwrap();
    let srv_b = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
    let h_b = start_ipc_server_with_options(
        srv_b,
        IpcServerOptions {
            runtime_dir: Some(ipc_dir.clone()),
            initial_roots: None,
            on_session_registered: Some(Arc::new(move |_, _| {
                *hb.lock() += 1;
            })),
            ..Default::default()
        },
    )
    .await
    .expect("start server B");

    let other = base.join("other");
    fs::create_dir_all(&other).unwrap();
    for (root, session) in [
        (&ws, None),
        (&other, Some("ambiguous")),
        (&ws, Some("retry")),
    ] {
        notify_session_start_in_dir(std::slice::from_ref(root), session, Some(&ipc_dir)).await;
        assert_eq!(*hits_a.lock() + *hits_b.lock(), 0);
        let raw = fs::read_to_string(h_b.discovery_path()).unwrap();
        assert!(
            !SessionDiscoveryRecord::from_json_str(&raw)
                .unwrap()
                .roots_verified
        );
    }
    fs::remove_file(record_a).unwrap();
    notify_session_start_in_dir(std::slice::from_ref(&ws), Some("conv-one"), Some(&ipc_dir)).await;

    assert_eq!(
        *hits_a.lock() + *hits_b.lock(),
        1,
        "one SessionStart must claim at most one unverified fallback server"
    );

    h_b.shutdown().await;
    h_a.shutdown().await;
    let _ = fs::remove_dir_all(&base);
}

#[tokio::test]
async fn pre_invocation_reannounces_until_a_live_server_acknowledges() {
    use crate::ipc::server::{IpcServerOptions, start_ipc_server_with_options};
    use crate::protocol::McpServer;
    use crate::tools::register_tools_with_mode;
    use parking_lot::Mutex;
    use std::sync::Arc;

    let base = short_ipc_test_base("pre-inv-ann");
    let ws = base.join("ws");
    let ipc_dir = base.join("rt");
    let state_dir = base.join("state");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&ipc_dir).expect("mkdir rt");
    let payload = json!({
        "invocationNum": 0,
        "conversationId": "conv-ann",
        "cwd": ws.to_string_lossy(),
    })
    .to_string();
    let marker = state_dir.join(format!(
        "announce-{}.json",
        agyrs_core::paths::short_str_hash("conv-ann")
    ));
    let pre_invocation =
        || crate::hooks::run_hook_pre_invocation_with(&payload, Some(&ipc_dir), Some(&state_dir));

    fs::create_dir_all(ws.join(".git/refs/heads")).unwrap();
    fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(ws.join(".git/refs/heads/main"), "11111111111111111111\n").unwrap();
    // 1. No server yet (resumed conversation before the MCP server is up): nothing to mark.
    assert_eq!(pre_invocation().await, "{}");
    assert!(!marker.exists(), "no acknowledgement must leave no marker");
    fs::write(ws.join(".git/refs/heads/main"), "22222222222222222222\n").unwrap();
    assert!(
        pre_invocation()
            .await
            .contains("External git/workspace state changed")
    );

    let start = |hits: Arc<Mutex<Vec<Vec<PathBuf>>>>| {
        let ipc_dir = ipc_dir.clone();
        async move {
            let srv = Arc::new(McpServer::new(register_tools_with_mode(None, false, None)));
            start_ipc_server_with_options(
                srv,
                IpcServerOptions {
                    runtime_dir: Some(ipc_dir),
                    initial_roots: None,
                    on_session_registered: Some(Arc::new(move |roots, _| {
                        hits.lock().push(roots.to_vec());
                    })),
                    ..Default::default()
                },
            )
            .await
            .expect("start server")
        }
    };

    // 2. A server that started after SessionStart is claimed on the next invocation.
    let hits_a = Arc::new(Mutex::new(Vec::new()));
    let h_a = start(Arc::clone(&hits_a)).await;
    assert!(
        pre_invocation()
            .await
            .contains("External git/workspace state changed")
    );
    assert_eq!(
        pre_invocation().await,
        "{}",
        "successful directory ACK advances drift baseline"
    );
    assert_eq!(
        hits_a.lock().len(),
        1,
        "late server must receive RegisterSession"
    );
    assert!(marker.exists(), "acknowledgement must be recorded");

    // 3. While that server is live, later invocations skip the IPC round trip.
    pre_invocation().await;
    pre_invocation().await;
    assert_eq!(
        hits_a.lock().len(),
        1,
        "live acknowledgement must suppress re-announce"
    );

    // 4. A replacement server (restart / hot swap) is announced again.
    h_a.shutdown().await;
    tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
    let hits_b = Arc::new(Mutex::new(Vec::new()));
    let h_b = start(Arc::clone(&hits_b)).await;
    pre_invocation().await;
    assert_eq!(
        hits_b.lock().len(),
        1,
        "replacement server must be re-announced"
    );
    assert_eq!(hits_a.lock().len(), 1);

    h_b.shutdown().await;
    let _ = fs::remove_dir_all(&base);
}

mod mock_invalidation {
    use super::*;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use tokio::net::windows::named_pipe::ServerOptions;
    use tokio_util::sync::CancellationToken;

    // The test runner remains alive while the isolated child exercises real discovery.
    // A foreign build accepts invalidation frames but cannot receive forwarded tools.
    pub(super) fn other_resident(path: &Path) -> SessionDiscoveryRecord {
        let mut record =
            SessionDiscoveryRecord::from_json_str(&fs::read_to_string(path).unwrap()).unwrap();
        record.pid = std::env::var("AGYRS_TEST_PARENT_PID")
            .unwrap()
            .parse()
            .unwrap();
        record.build_profile = Some("other-build".to_string());
        record
    }

    pub(super) async fn spawn_mock_invalidate_peer(
        tag: &str,
        roots: &[PathBuf],
        ipc_dir: &Path,
        file_name: &str,
    ) -> (
        Arc<Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
        CancellationToken,
    ) {
        let token = generate_session_token();
        let pipe = format!(
            r"\\.\pipe\agyrs-ipc-mock-{tag}-{}-{}",
            std::process::id(),
            &token[..12]
        );
        let first_pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe)
            .expect("create mock pipe");
        let rec = SessionDiscoveryRecord {
            version: IPC_PROTOCOL_VERSION,
            pid: std::process::id(),
            endpoint: pipe.clone(),
            token,
            roots: roots
                .iter()
                .map(|r| canonicalize_best_effort(r).to_string_lossy().into_owned())
                .collect(),
            roots_verified: true,
            default_scopes: Vec::new(),
            sessions: Vec::new(),
            created_at_ms: now_unix_ms(),
            process_creation_100ns: None,
            build_profile: Some(current_ipc_build_profile().to_string()),
        };
        write_discovery_file_atomic(&ipc_dir.join(file_name), &rec).expect("write mock discovery");

        let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&received);
        let stop = CancellationToken::new();
        let stop_clone = stop.clone();
        let task = tokio::spawn(async move {
            let mut current = first_pipe;
            loop {
                tokio::select! {
                    biased;
                    () = stop_clone.cancelled() => break,
                    res = current.connect() => {
                        if res.is_err() {
                            break;
                        }
                        let connected = current;
                        let next = ServerOptions::new()
                            .reject_remote_clients(true)
                            .create(&pipe);
                        let mut reader = BufReader::new(connected);
                        if let Ok(Some(line)) = read_bounded_ndjson_line_buf(&mut reader, 65_536).await
                            && let Ok(frame) = serde_json::from_str::<Value>(&line)
                        {
                            rec_clone.lock().push(frame);
                            let mut stream = reader.into_inner();
                            let _ = write_ndjson_value(
                                &mut stream,
                                &json!({"v": IPC_PROTOCOL_VERSION, "ok": true}),
                            )
                            .await;
                        }
                        match next {
                            Ok(p) => current = p,
                            Err(_) => break,
                        }
                    }
                }
            }
        });
        (received, task, stop)
    }
}

fn isolated_invalidation_host(modes: &[&str]) -> Option<(String, PathBuf, PathBuf)> {
    // Check implicit and explicit default directories as well as private scopes.
    // Never mutate the test runner's process environment or contact an installed host.
    const CHILD: &str = "AGYRS_TEST_INVALIDATION_HOST";
    let Ok(mode) = std::env::var(CHILD) else {
        let thread = std::thread::current();
        let test = thread.name().expect("libtest case name");
        for &mode in modes {
            let local = short_ipc_test_base(mode);
            fs::create_dir(&local).expect("exclusive private LocalAppData");
            let mut child = std::process::Command::new(std::env::current_exe().expect("test exe"));
            child
                .args(["--exact", test])
                .current_dir(&local)
                .env(CHILD, mode)
                .env("AGYRS_TEST_PARENT_PID", std::process::id().to_string())
                .env("LOCALAPPDATA", &local)
                .env("AGYRS_PLUGIN_DATA", local.join("data"))
                .env("AGYRS_WORKSPACE_BROKER", "0")
                .env_remove(ENV_NO_IPC)
                .env_remove(ENV_IPC_DIR)
                .env_remove(ENV_IPC_ENDPOINT)
                .env_remove(ENV_IPC_TOKEN);
            if mode == "explicit" {
                child.env(ENV_IPC_DIR, local.join("agyrs/ipc"));
            } else if mode == "custom" {
                child.env(ENV_IPC_DIR, local.join("private/agyrs/ipc"));
            } else if mode == "endpoint" {
                let name = format!(r"\\.\pipe\agyrs-test-{}", generate_session_token());
                child
                    .env(ENV_IPC_ENDPOINT, name)
                    .env(ENV_IPC_TOKEN, generate_session_token());
            } else if mode == "disabled" {
                child.env(ENV_NO_IPC, "1");
            }
            let result = child.output().expect("run isolated IPC test");
            fs::remove_dir_all(&local).expect("remove private fixture");
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains("1 passed"),
                "{mode}: {stdout} {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        return None;
    };

    let local =
        agyrs_core::paths::strip_windows_verbatim(agyrs_core::paths::canonicalize_best_effort(
            &std::env::current_dir().expect("private LocalAppData"),
        ));
    assert!(agyrs_core::paths::is_same_dir(
        &local,
        Path::new(&std::env::var_os("LOCALAPPDATA").expect("private IPC fixture")),
    ));
    let peer_dir = resolve_ipc_runtime_dir().expect("local IPC directory");
    assert_eq!(
        client::uses_default_ipc_dir(),
        matches!(mode.as_str(), "agyrs" | "explicit" | "disabled")
    );
    Some((mode, local, peer_dir))
}

#[tokio::test]
async fn only_same_directory_residents_exchange_verified_same_workspace_invalidations() {
    use client::{
        notify_external_writes_in_dir, notify_session_start_in_dir, try_forward_tool_in_dir,
    };
    use mock_invalidation::spawn_mock_invalidate_peer;

    let modes = ["agyrs", "explicit", "custom", "endpoint", "disabled"];
    let Some((mode, local, peer_dir)) = isolated_invalidation_host(&modes) else {
        return;
    };
    let root = local.join("repo");
    fs::create_dir(&root).expect("workspace");
    let roots = std::slice::from_ref(&root);
    let (frames, task, stop) = spawn_mock_invalidate_peer(
        "private",
        roots,
        &local.join("other/ipc"),
        "session-peer.json",
    )
    .await;
    let changed = [PathBuf::from("src/lib.rs")];
    notify_external_writes_in_dir(&root, &changed, Some(&peer_dir)).await;
    assert!(
        frames.lock().is_empty(),
        "explicit directory must stay local"
    );
    if mode != "endpoint" {
        notify_session_start_in_dir(roots, Some("local-session"), None).await;
        let args = serde_json::Map::new();
        assert!(
            try_forward_tool_in_dir("batch_search", &args, &root, 9800, 1, None)
                .await
                .is_none()
        );
        assert!(frames.lock().is_empty(), "tool or session reached the peer");
        assert!(!client::notify_git_drift_with_ack(&root, None).await);
        assert!(frames.lock().is_empty(), "Git drift ACK must be local");
    }
    client::notify_peer_writes(&root, roots, &changed).await;
    notify_external_writes_in_dir(&root, &changed, None).await;
    stop.cancel();
    task.await.unwrap();
    assert!(
        frames.lock().is_empty(),
        "another IPC directory received a frame"
    );

    let (frames, task, stop) =
        spawn_mock_invalidate_peer("peer", roots, &peer_dir, "session-peer.json").await;
    let path = peer_dir.join("session-peer.json");
    let mut peer_record = mock_invalidation::other_resident(&path);
    for (advertised, verified) in [
        (&root, false),
        (&local, true),
        (&local.join("repo-other"), true),
        (&PathBuf::from("repo"), true),
    ] {
        peer_record.roots = vec![advertised.to_string_lossy().into_owned()];
        peer_record.roots_verified = verified;
        write_discovery_file_atomic(&path, &peer_record).expect("publish other scope");
        client::notify_peer_writes(&root, roots, &changed).await;
        assert!(frames.lock().is_empty(), "unrelated or unverified peer");
    }
    peer_record.roots = vec![root.to_string_lossy().into_owned()];
    peer_record.roots_verified = true;
    write_discovery_file_atomic(&path, &peer_record).expect("publish verified peer");
    client::notify_peer_writes(&root, roots, &[PathBuf::from("../outside.txt")]).await;
    assert!(frames.lock().is_empty(), "outside path reached the peer");
    let (local_frames, local_task, local_stop) =
        spawn_mock_invalidate_peer("local", roots, &peer_dir, "session-local.json").await;
    if !matches!(mode.as_str(), "endpoint" | "disabled") {
        write_discovery_file_atomic(&peer_dir.join("session-duplicate.json"), &peer_record)
            .expect("duplicate peer record");
    }
    notify_external_writes_in_dir(&root, &changed, None).await;
    let applied = agyrs_edits::MutationSet {
        changed_paths: vec![root.join("src/lib.rs")],
        created_paths: vec![root.join("src/lib.rs")],
        ..Default::default()
    };
    let peer_call = || crate::protocol::ToolCallOverrides {
        notify_peer: true,
        ..Default::default()
    };
    crate::lsp_rename::notify_after_apply(&applied, &root, Default::default()).await;
    crate::lsp_rename::notify_after_apply(&applied, &root, peer_call()).await;
    // Replaying a cached preview must invalidate the same peer as an explicit edit.
    let tool = crate::tools::register_tools_with_mode(None, false, None)
        .into_iter()
        .find(|tool| tool.name == "apply_edits")
        .expect("apply tool");
    let apply = |payload: serde_json::Value| {
        (tool.handler)(
            payload.as_object().unwrap().clone(),
            Some(root.clone()),
            peer_call(),
        )
    };
    let preview = apply(json!({"dry_run":true,"session_id":"peer-replay",
        "edits":[{"path":"replay.txt","create":"new"}]}))
    .await;
    assert!(!preview.is_error, "{}", preview.text);
    let plan_id = preview.structured_content.expect("preview")["plan_id"].clone();
    assert!(plan_id.is_string());
    let commit = apply(json!({"plan_id":plan_id,"session_id":"peer-replay"})).await;
    assert!(!commit.is_error, "{}", commit.text);
    assert_eq!(fs::read(root.join("replay.txt")).unwrap(), b"new");
    let rollback = agyrs_edits::MutationSet {
        changed_paths: vec![root.join("before.rs")],
        ..Default::default()
    };
    crate::lsp_rename::notify_after_mutation(&rollback, &root, peer_call()).await;
    stop.cancel();
    local_stop.cancel();
    task.await.expect("stop peer");
    local_task.await.expect("stop local host");
    let local_count = usize::from(!matches!(mode.as_str(), "endpoint" | "disabled"));
    assert_eq!(local_frames.lock().len(), local_count);
    let frames = frames.lock();
    if !matches!(mode.as_str(), "endpoint" | "disabled") {
        assert_eq!(frames.len(), 4);
        let applied_paths: Vec<PathBuf> =
            serde_json::from_value(frames[1]["paths"].clone()).unwrap();
        assert_eq!(applied_paths, [root.join("src/lib.rs")]);
        assert_eq!(frames[2]["paths"], json!([root.join("replay.txt")]));
        assert_eq!(frames[3]["paths"], json!([root.join("before.rs")]));
        assert_eq!(frames[0]["op"], INVALIDATE_PATHS_OP);
        assert_eq!(frames[0]["paths"], json!(changed));
        assert_eq!(frames[0]["cwd"], json!(root));
        assert_eq!(frames[0]["token"], peer_record.token);
        assert_eq!(frames[0].as_object().expect("invalidation frame").len(), 5);
    } else {
        assert!(
            frames.is_empty(),
            "an explicit endpoint or disabled IPC reached a resident"
        );
    }
}

#[tokio::test]
async fn resident_writes_notify_other_verified_sessions_in_the_same_host() {
    use mock_invalidation::spawn_mock_invalidate_peer;

    let modes = ["agyrs", "explicit", "custom", "endpoint", "disabled"];
    let Some((mode, local, _)) = isolated_invalidation_host(&modes) else {
        return;
    };
    let root = local.join("workspace");
    fs::create_dir(&root).unwrap();
    let dir = resolve_ipc_runtime_dir().unwrap();
    let roots = std::slice::from_ref(&root);
    let own = spawn_mock_invalidate_peer("own", roots, &dir, "session-own.json").await;
    let other = spawn_mock_invalidate_peer("other", roots, &dir, "session-other.json").await;
    let unverified =
        spawn_mock_invalidate_peer("unverified", roots, &dir, "session-unverified.json").await;
    for (name, verified) in [("other", true), ("unverified", false)] {
        let file = dir.join(format!("session-{name}.json"));
        let mut record = mock_invalidation::other_resident(&file);
        record.roots_verified = verified;
        write_discovery_file_atomic(&file, &record).unwrap();
    }
    fs::copy(
        dir.join("session-other.json"),
        dir.join("session-copy.json"),
    )
    .unwrap();
    let paths = [root.join("dep.py")];
    client::notify_peer_writes(&root, roots, &paths).await;
    assert!(own.0.lock().is_empty(), "must not echo the invalidation");
    assert!(unverified.0.lock().is_empty());
    let received = other.0.lock().clone();
    for (_, task, stop) in [own, other, unverified] {
        stop.cancel();
        task.await.unwrap();
    }
    if matches!(mode.as_str(), "endpoint" | "disabled") {
        assert!(received.is_empty());
    } else {
        assert_eq!(
            received.len(),
            1,
            "{mode} must invalidate the other session exactly once"
        );
        assert_eq!(received[0]["op"], INVALIDATE_PATHS_OP);
        assert_eq!(received[0]["cwd"], json!(root));
        assert_eq!(received[0]["paths"], json!(paths));
    }
}

#[tokio::test]
async fn local_cli_write_notifies_every_nested_writable_peer_root() {
    use mock_invalidation::spawn_mock_invalidate_peer;

    let Some((_, local, peer_dir)) = isolated_invalidation_host(&["explicit"]) else {
        return;
    };
    let root = local.join("workspace");
    let middle = root.join("pkg");
    let nested = middle.join("lib").join("src");
    fs::create_dir_all(&nested).unwrap();
    let file = nested.join("a.ts");
    fs::write(&file, "const n = 1;").unwrap();
    let roots = [root.clone(), middle.clone(), nested.clone()];
    let all = spawn_mock_invalidate_peer("all", &roots, &peer_dir, "session-all.json").await;
    let mid = spawn_mock_invalidate_peer("mid", &roots[1..2], &peer_dir, "session-mid.json").await;
    let undeclared = spawn_mock_invalidate_peer(
        "undeclared",
        &[middle.join("lib")],
        &peer_dir,
        "session-undeclared.json",
    )
    .await;
    let result = crate::cli::run_cli_subcommand(
        "apply",
        &[
            "--cwd".into(),
            root.to_string_lossy().into_owned(),
            "--writable-dir".into(),
            middle.to_string_lossy().into_owned(),
            "--writable-dir".into(),
            nested.to_string_lossy().into_owned(),
            "--path".into(),
            "pkg/lib/src/a.ts".into(),
            "--target".into(),
            "n = 1".into(),
            "--replacement".into(),
            "n = 2".into(),
            "--session-id".into(),
            "nested-write".into(),
        ],
        None,
    )
    .await;
    assert_eq!(result.exit_code, 0, "{} {}", result.stdout, result.stderr);
    assert_eq!(fs::read_to_string(&file).unwrap(), "const n = 2;");
    for ((frames, task, stop), expected) in
        [(mid, &roots[1..2]), (all, &roots[..]), (undeclared, &[])]
    {
        stop.cancel();
        task.await.unwrap();
        let mut received = Vec::new();
        for frame in frames.lock().iter() {
            assert_eq!(frame["op"], INVALIDATE_PATHS_OP);
            assert_eq!(frame["paths"], json!([file]));
            received.push(PathBuf::from(frame["cwd"].as_str().unwrap()));
        }
        received.sort();
        assert_eq!(received, expected);
    }
}

#[tokio::test]
async fn forwarded_writes_and_rollbacks_notify_each_declared_peer_root() {
    use crate::protocol::CodeTools;
    use crate::tools::register_tools_with_mode;
    use mock_invalidation::spawn_mock_invalidate_peer;
    use std::sync::Arc;

    let Some((_, local, peer_dir)) = isolated_invalidation_host(&["agyrs", "explicit", "custom"])
    else {
        return;
    };
    let a = local.join("a");
    let b = local.join("b");
    let other = local.join("other");
    let sub = a.join("src");
    for dir in [&sub, &b, &other] {
        fs::create_dir_all(dir).unwrap();
    }
    let first = sub.join("first.txt");
    let second = b.join("second.txt");
    let unchanged = sub.join("unchanged.txt");
    for path in [&first, &second, &unchanged] {
        fs::write(path, "old").unwrap();
    }
    let roots = vec![a.clone(), b.clone(), other.clone()];
    let (_tx, rx) = tokio::sync::watch::channel(roots.clone());
    let tools = Arc::new(CodeTools::new(
        register_tools_with_mode(None, false, None),
        true,
    ));
    let server = server::start_ipc_server_for_tools(tools, rx, Default::default())
        .await
        .unwrap();
    let both =
        spawn_mock_invalidate_peer("both", &roots[..2], &peer_dir, "session-both.json").await;
    let sibling =
        spawn_mock_invalidate_peer("sibling", &roots[1..2], &peer_dir, "session-b.json").await;
    let unrelated =
        spawn_mock_invalidate_peer("other", &roots[2..], &peer_dir, "session-other.json").await;
    let private = spawn_mock_invalidate_peer(
        "private",
        &roots,
        &local.join("private/ipc"),
        "session-private.json",
    )
    .await;
    for name in ["both", "b", "other"] {
        let file = peer_dir.join(format!("session-{name}.json"));
        let record = mock_invalidation::other_resident(&file);
        write_discovery_file_atomic(&file, &record).unwrap();
    }
    fs::copy(
        peer_dir.join("session-both.json"),
        peer_dir.join("session-copy.json"),
    )
    .unwrap();

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (cwd, cross_root) in [(&sub, false), (&a, true)] {
        let mut edits = vec![
            json!({"path": unchanged.strip_prefix(cwd).unwrap(), "target":"old", "replacement":"old"}),
            json!({"path": first.strip_prefix(cwd).unwrap(), "target":"old", "replacement":"new"}),
        ];
        if cross_root {
            edits.push(json!({"path":second,"target":"old","replacement":"new"}));
            edits
                .push(json!({"path":other.join("missing.txt"),"target":"old","replacement":"new"}));
        }
        for (tool, mut args, contents) in [
            (
                "apply_edits",
                json!({"edits": edits, "best_effort": cross_root}),
                "new",
            ),
            (
                "checkpoint",
                json!({"action":"rollback","target":"last"}),
                "old",
            ),
        ] {
            args["session_id"] = json!("peer-writes");
            let out = client::try_forward_tool_in_dir(
                tool,
                args.as_object().unwrap(),
                cwd,
                9800,
                30,
                None,
            )
            .await
            .expect("forwarded to resident");
            let partial = cross_root && tool == "apply_edits";
            assert_eq!(out.is_error, partial, "{}", out.text);
            if partial {
                assert_eq!(
                    out.structured_content.unwrap()["failed_edit_indices"],
                    json!([3])
                );
            }
            assert_eq!(fs::read_to_string(&unchanged).unwrap(), "old");
            assert_eq!(fs::read_to_string(&first).unwrap(), contents);
            assert_eq!(
                fs::read_to_string(&second).unwrap(),
                if cross_root { contents } else { "old" }
            );
            assert!(unrelated.0.lock().is_empty());
            assert!(private.0.lock().is_empty());

            // Compare the received frames, independent of file watchers and delivery order.
            let mut frames = Vec::new();
            for (name, peer) in [("both", &both), ("sibling", &sibling)] {
                let mut batch = std::mem::take(&mut *peer.0.lock());
                batch.sort_by(|x, y| x["cwd"].as_str().cmp(&y["cwd"].as_str()));
                for frame in batch {
                    assert_eq!(frame["op"], INVALIDATE_PATHS_OP);
                    frames.push(json!([name, frame["cwd"], frame["paths"]]));
                }
            }
            actual.push(frames);
            let mut want = vec![json!(["both", a, [first]])];
            if cross_root {
                want.push(json!(["both", b, [second]]));
                want.push(json!(["sibling", b, [second]]));
            }
            expected.push(want);
        }
    }
    server.shutdown().await;
    for (_, task, stop) in [both, sibling, unrelated, private] {
        stop.cancel();
        task.await.expect("stop mock peer");
    }
    assert_eq!(
        actual, expected,
        "subdir write/rollback, sibling write/rollback"
    );
}

#[tokio::test]
async fn notify_external_writes_notifies_both_parent_and_subworkspace_resident_servers() {
    use crate::ipc::client::notify_external_writes_in_dir;
    use agyrs_core::paths::is_same_dir;
    use mock_invalidation::spawn_mock_invalidate_peer;

    let base = short_ipc_test_base("parent-sub-inv");
    let parent = base.join("parent");
    let sub = parent.join("sub_repo");
    let ipc_dir = base.join("rt");
    let ipc_dir_dup = base.join("rt-dup");
    fs::create_dir_all(sub.join(".git")).expect("mkdir sub/.git");
    fs::create_dir_all(sub.join("src")).expect("mkdir sub/src");
    fs::create_dir_all(&ipc_dir).expect("mkdir rt");
    fs::create_dir_all(&ipc_dir_dup).expect("mkdir rt-dup");
    let target_file = sub.join("src").join("lib.rs");
    fs::write(&target_file, "pub fn touched() -> u32 { 1 }\n").expect("write lib.rs");

    // 1. Separate parent-root and subworkspace-root resident servers both receive InvalidatePaths.
    let (parent_frames, parent_task, parent_stop) = spawn_mock_invalidate_peer(
        "parent",
        std::slice::from_ref(&parent),
        &ipc_dir,
        "session-parent.json",
    )
    .await;
    let (sub_frames, sub_task, sub_stop) = spawn_mock_invalidate_peer(
        "sub",
        std::slice::from_ref(&sub),
        &ipc_dir,
        "session-sub.json",
    )
    .await;

    notify_external_writes_in_dir(&parent, std::slice::from_ref(&target_file), Some(&ipc_dir))
        .await;

    {
        let pf = parent_frames.lock();
        assert_eq!(pf.len(), 1, "parent server must receive 1 frame: {pf:?}");
        assert_eq!(pf[0]["op"], json!(INVALIDATE_PATHS_OP));
        assert!(is_same_dir(
            Path::new(pf[0]["cwd"].as_str().expect("parent cwd")),
            &parent
        ));
    }
    {
        let sf = sub_frames.lock();
        assert_eq!(
            sf.len(),
            1,
            "subworkspace server must also receive 1 frame: {sf:?}"
        );
        assert_eq!(sf[0]["op"], json!(INVALIDATE_PATHS_OP));
        assert!(is_same_dir(
            Path::new(sf[0]["cwd"].as_str().expect("sub cwd")),
            &sub
        ));
        let paths = sf[0]["paths"].as_array().expect("sub paths array");
        assert!(
            paths
                .iter()
                .any(|p| p.as_str().is_some_and(|s| s.ends_with("lib.rs"))),
            "unexpected sub paths: {paths:?}"
        );
    }

    let mutation = agyrs_edits::MutationSet {
        changed_paths: vec![target_file.clone()],
        affected_roots: vec![parent.clone()],
        ..Default::default()
    };
    client::notify_external_mutation(&mutation, &parent, Some(&ipc_dir)).await;
    assert_eq!(parent_frames.lock().len(), 2);
    assert_eq!(sub_frames.lock().len(), 2);

    let below = sub.join("src");
    let nested_mutation = agyrs_edits::MutationSet {
        changed_paths: vec![target_file.clone()],
        affected_roots: vec![below.clone()],
        ..Default::default()
    };
    client::notify_external_mutation(&nested_mutation, &below, Some(&ipc_dir)).await;
    for frames in [&parent_frames, &sub_frames] {
        let frames = frames.lock();
        assert_eq!(
            frames.len(),
            3,
            "a subdirectory CLI must reach its parent workspace"
        );
        assert_eq!(frames[2]["cwd"], json!(canonicalize_best_effort(&below)));
        assert_eq!(frames[2]["paths"], json!([target_file]));
    }

    parent_stop.cancel();
    sub_stop.cancel();
    let _ = parent_task.await;
    let _ = sub_task.await;

    // 2. A single server advertising both parent and sub roots is deduplicated (notified once).
    let (both_frames, both_task, both_stop) = spawn_mock_invalidate_peer(
        "both",
        &[parent.clone(), sub],
        &ipc_dir_dup,
        "session-both.json",
    )
    .await;
    notify_external_writes_in_dir(
        &parent,
        std::slice::from_ref(&target_file),
        Some(&ipc_dir_dup),
    )
    .await;
    assert_eq!(
        both_frames.lock().len(),
        1,
        "server matching both parent and sub roots must only be notified once"
    );
    client::notify_external_mutation(&mutation, &parent, Some(&ipc_dir_dup)).await;
    assert_eq!(
        both_frames.lock().len(),
        2,
        "a narrower alias must not duplicate a mutation"
    );
    both_stop.cancel();
    let _ = both_task.await;

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn proptest_bounded_ndjson_line_limits_crlf_and_invalid_utf8() {
    use proptest::prelude::*;

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("build current-thread runtime");
    let mut runner = proptest::test_runner::TestRunner::default();

    runner
        .run(
            &(
                "[a-zA-Z0-9_ :,{}\\[\\]\"./-]{0,96}",
                any::<bool>(),
                1usize..=96usize,
            ),
            |(line, crlf, limit)| {
                let suffix = if crlf { "\r\n" } else { "\n" };
                let wire = format!("{line}{suffix}");
                let raw_len_before_lf = if crlf { line.len() + 1 } else { line.len() };
                rt.block_on(async {
                    let mut reader = BufReader::new(wire.as_bytes());
                    let res = read_bounded_ndjson_line_buf(&mut reader, limit).await;
                    if raw_len_before_lf <= limit {
                        prop_assert_eq!(res, Ok(Some(line)));
                    } else {
                        prop_assert_eq!(res, Err(FrameReadError::TooLarge));
                    }
                    Ok(())
                })
            },
        )
        .expect("bounded ndjson proptest");

    runner
        .run(
            &(
                proptest::collection::vec(0x80u8..=0xffu8, 1..=16),
                any::<bool>(),
            ),
            |(bad_bytes, with_nl)| {
                // Skip accidental valid UTF-8 multi-byte sequences.
                if std::str::from_utf8(&bad_bytes).is_ok() {
                    return Ok(());
                }
                let mut wire = bad_bytes;
                if with_nl {
                    wire.push(b'\n');
                }
                rt.block_on(async {
                    let mut reader = BufReader::new(wire.as_slice());
                    let res = read_bounded_ndjson_line_buf(&mut reader, 64).await;
                    prop_assert_eq!(res, Err(FrameReadError::InvalidUtf8));
                    Ok(())
                })
            },
        )
        .expect("invalid utf8 ndjson proptest");
}
