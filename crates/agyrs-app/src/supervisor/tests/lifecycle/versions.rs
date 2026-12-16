//! Version selection, startup fingerprinting, and rollback on failed Codex handoff.

use super::*;

const SECOND: &str = "5.0.1-local.101.habcdef012345";
const THIRD: &str = "5.0.1-local.102.habcdef012346";

struct Managed {
    current: MockSpawner,
    next: Arc<MockSpawner>,
}

impl WorkerSpawner for Managed {
    fn spawn_worker(&self) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>> {
        self.current.spawn_worker()
    }

    fn codex_target(&self, _: &str, _: &str) -> Result<Arc<dyn WorkerSpawner>, String> {
        Ok(Arc::<MockSpawner>::clone(&self.next))
    }
}

async fn request_version(
    host: &ProxyHost,
    version: &str,
    sha: &str,
) -> oneshot::Receiver<ReloadOutcome> {
    let (reply, rx) = oneshot::channel();
    host.commands
        .send(ControlCommand::ReloadCodex {
            version: version.to_owned(),
            request: ReloadRequest {
                expected_sha256: Some(sha.repeat(64)),
                force: false,
                reply,
            },
        })
        .await
        .unwrap();
    rx
}

#[tokio::test]
async fn codex_handoffs_coalesce_only_identical_targets_and_queue_other_versions() {
    let entered = CancellationToken::new();
    let release = CancellationToken::new();
    let started = entered.clone();
    let permit = release.clone();
    let tools = vec![json!({"name":"read", "inputSchema":{"type":"object"}})];
    let serve = || scripted_worker(tools.clone(), Arc::new(AtomicU64::new(0)), "normal");
    let delayed = serve();
    let slow: ScriptFn = Arc::new(move |pid, input, output| {
        let worker = delayed(pid, input, output);
        let permit = permit.clone();
        started.cancel();
        Box::pin(async move {
            permit.cancelled().await;
            worker.await;
        })
    });
    let mut host = ProxyHost::start(Arc::new(Managed {
        current: MockSpawner::new(vec![Ok((1, Some("0".repeat(64)), serve()))]),
        next: Arc::new(MockSpawner::new(vec![
            Ok((2, Some("a".repeat(64)), slow)),
            Ok((3, Some("b".repeat(64)), serve())),
        ])),
    }))
    .await;
    host.writer
        .write_all(b"{\"id\":1,\"method\":\"initialize\"}\n")
        .await
        .unwrap();
    read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    let first = request_version(&host, SECOND, "a").await;
    timeout(Duration::from_secs(2), entered.cancelled())
        .await
        .unwrap();
    let duplicate = request_version(&host, SECOND, "A").await;
    let (reply, plain) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply,
        }))
        .await
        .unwrap();
    let expired = request_version(&host, THIRD, "c").await;
    let third = request_version(&host, THIRD, "b").await;
    assert_eq!(status(&host.commands).await.state, "swapping");
    let plain = timeout(Duration::from_secs(1), plain)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plain.status, "failed");
    assert!(
        plain
            .error
            .unwrap()
            .contains("Codex version change pending")
    );
    // The timed-out request must not consume the only remaining candidate.
    drop(expired);
    release.cancel();
    for (reply, pid) in [(first, 2), (duplicate, 2), (third, 3)] {
        let outcome = timeout(Duration::from_secs(2), reply)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.status, "reloaded", "{outcome:?}");
        assert_eq!(outcome.new_worker_pid, Some(pid));
    }
    assert_eq!(status(&host.commands).await.worker_pid, 3);
    host.close().await;
}

#[tokio::test]
async fn managed_handoff_rejects_contract_or_digest_drift_and_preserves_deferred_target() {
    async fn switch(host: &ProxyHost) -> ReloadOutcome {
        timeout(
            Duration::from_secs(2),
            request_version(host, SECOND, "a").await,
        )
        .await
        .unwrap()
        .unwrap()
    }

    let jobs = Arc::new(AtomicU64::new(0));
    let script = |name: &str, ty: &str| {
        scripted_worker(
            vec![json!({
                "name":name, "inputSchema":{"type":"object", "properties":{"value":{"type":ty}}}
            })],
            Arc::clone(&jobs),
            "normal",
        )
    };
    let mut host = ProxyHost::start(Arc::new(Managed {
        current: MockSpawner::new(vec![Ok((
            1,
            Some("0".repeat(64)),
            script("read", "string"),
        ))]),
        next: Arc::new(MockSpawner::new(vec![
            Ok((2, Some("a".repeat(64)), script("write", "string"))),
            Ok((3, Some("a".repeat(64)), script("read", "number"))),
            Ok((4, Some("b".repeat(64)), script("read", "string"))),
            Ok((9, Some("a".repeat(64)), scripted_worker(
                vec![json!({"name":"read","inputSchema":{"type":"object","properties":{"value":{"type":"string"}}}})],
                Arc::clone(&jobs),
                "slim",
            ))),
            Ok((5, Some("a".repeat(64)), script("read", "string"))),
        ])),
    }))
    .await;
    write_framed(&mut host.writer, WireFormat::Ndjson, json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"protocolVersion":"2025-11-25"}
    }).to_string()).await.unwrap();
    read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    for message in ["schema", "schema", "SHA-256", "Tree-sitter"] {
        let rejected = switch(&host).await;
        assert_eq!(rejected.status, "failed");
        assert!(
            rejected.error.as_deref().unwrap().contains(message),
            "{rejected:?}"
        );
        assert_eq!(status(&host.commands).await.worker_pid, 1);
    }
    jobs.store(1, Ordering::SeqCst);
    assert_eq!(switch(&host).await.status, "deferred");
    assert_eq!(switch(&host).await.status, "deferred");
    assert_eq!(reload(&host, None).await.await.unwrap().status, "failed");
    assert_eq!(status(&host.commands).await.worker_pid, 1);
    jobs.store(0, Ordering::SeqCst);
    host.writer
        .write_all(b"{\"id\":2,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    wait_for_status(&host.commands, |s| s.worker_pid == 5).await;
    host.close().await;

    // Closing the candidate's input just after tools/list must keep the serving
    // worker alive, including its launch path for the next same-directory reload.
    let mut broken = MockSpawner::new(vec![Ok((
        6,
        Some("a".repeat(64)),
        scripted_worker(
            vec![
                json!({"name":"read","inputSchema":{"type":"object", "properties":{"value":{"type":"string"}}}}),
            ],
            Arc::clone(&jobs),
            "exit_after_tools",
        ),
    ))]);
    broken.ipc_starts_paused = true;
    let mut host = ProxyHost::start(Arc::new(Managed {
        current: MockSpawner::new(vec![
            Ok((7, Some("0".repeat(64)), script("read", "string"))),
            Ok((8, Some("0".repeat(64)), script("read", "string"))),
        ]),
        next: Arc::new(broken),
    }))
    .await;
    host.writer
        .write_all(b"{\"id\":1,\"method\":\"initialize\"}\n")
        .await
        .unwrap();
    read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    let rejected = switch(&host).await;
    assert!(
        rejected
            .error
            .as_deref()
            .unwrap()
            .contains("IPC activation"),
        "{rejected:?}"
    );
    assert_eq!(status(&host.commands).await.worker_pid, 7);
    host.writer
        .write_all(b"{\"id\":2,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["result"]["pid"],
        7
    );
    let retry = reload(&host, None).await.await.unwrap();
    assert_eq!(retry.new_worker_pid, Some(8), "{retry:?}");
    host.close().await;
}

#[test]
fn tool_contract_ignores_prose_but_preserves_meta_and_literal_description_keys() {
    let mut tools = json!([{
        "name": "read",
        "inputSchema": {"type":"object", "properties": {
            "description": {"type":"integer", "description":"Nested input"},
            "args": {"type":"array","items":{"oneOf":[{"type":"string", "description":"Element"}]}}
        }},
        "outputSchema": {"$defs": {"item": {"description":"Output", "type":"object"}}},
        "_meta": {"anthropic/alwaysLoad": true}
    }]);
    let digest = |tools: &Value| compute_tools_digest(Some(tools)).unwrap();
    let first = digest(&tools);
    assert!(first.contract.is_some());
    tools[0]["inputSchema"]["properties"]["description"]["description"] = json!("Updated");
    tools[0]["inputSchema"]["properties"]["args"]["items"]["oneOf"][0]["description"] =
        json!("Changed");
    tools[0]["outputSchema"]["$defs"]["item"]["description"] = json!("Changed");
    assert_ne!(first, digest(&tools));
    assert_eq!(first.contract, digest(&tools).contract);
    tools[0]["_meta"]["anthropic/alwaysLoad"] = json!(false);
    assert_ne!(first.contract, digest(&tools).contract);
    tools[0]["_meta"]["anthropic/alwaysLoad"] = json!(true);
    tools[0]["inputSchema"]["properties"]["description"]["type"] = json!("string");
    assert_ne!(first.contract, digest(&tools).contract);
}

#[tokio::test]
async fn startup_fingerprint_keeps_stdio_live_and_avoids_reloading_the_same_build() {
    check_startup_fingerprint(false).await;
}

#[tokio::test]
async fn codex_reload_waits_for_same_version_startup_fingerprint() {
    check_startup_fingerprint(true).await;
}

async fn check_startup_fingerprint(codex: bool) {
    struct SlowHash {
        worker: MockSpawner,
        entered: CancellationToken,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl WorkerSpawner for SlowHash {
        fn spawn_worker(&self) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>> {
            self.worker.spawn_worker()
        }

        fn codex_version(&self) -> Option<&str> {
            Some("5.0.1-local.101.habcdef012345")
        }

        fn codex_target(&self, _: &str, _: &str) -> Result<Arc<dyn WorkerSpawner>, String> {
            Ok(Arc::new(MockSpawner::new(vec![])))
        }

        fn disk_stamp(&self) -> Option<FileStamp> {
            Some([1, 1, 100])
        }

        fn disk_sha256(&self) -> Option<String> {
            self.entered.cancel();
            self.release
                .lock()
                .recv_timeout(Duration::from_secs(5))
                .ok()?;
            Some("current".to_string())
        }
    }

    let entered = CancellationToken::new();
    let (release, wait) = std::sync::mpsc::sync_channel(1);
    let mut host = ProxyHost::start(Arc::new(SlowHash {
        worker: MockSpawner::new(vec![Ok((1, None, normal()))]),
        entered: entered.clone(),
        release: Mutex::new(wait),
    }))
    .await;
    timeout(Duration::from_secs(2), entered.cancelled())
        .await
        .unwrap();
    if codex {
        host.writer
            .write_all(b"{\"id\":1,\"method\":\"initialize\"}\n")
            .await
            .unwrap();
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    }
    let response = if codex {
        let (reply, receive) = oneshot::channel();
        host.commands
            .send(ControlCommand::ReloadCodex {
                version: "5.0.1-local.101.habcdef012345".to_owned(),
                request: ReloadRequest {
                    expected_sha256: Some("CURRENT".to_owned()),
                    force: false,
                    reply,
                },
            })
            .await
            .unwrap();
        receive
    } else {
        reload(&host, Some("CURRENT")).await
    };
    assert_eq!(status(&host.commands).await.state, "checking_hash");
    if codex {
        assert_eq!(reload(&host, None).await.await.unwrap().status, "failed");
    }
    host.writer
        .write_all(b"{\"id\":7,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["id"],
        7
    );
    release.send(()).unwrap();
    let result = timeout(Duration::from_secs(2), response)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.status, "unchanged");
    assert_eq!(result.active_sha.as_deref(), Some("current"));
    host.close().await;
}
