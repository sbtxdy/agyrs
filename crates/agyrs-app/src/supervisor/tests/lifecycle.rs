//! Deterministic interleavings for the supervisor's handover, recovery and output paths.

use super::*;
use crate::supervisor::control::{ReloadOutcome, StatusOutcome};
use agyrs_core::mcp_proto::WORKER_IPC_PAUSE;

mod backpressure;

async fn reload(host: &ProxyHost, sha: Option<&str>) -> oneshot::Receiver<ReloadOutcome> {
    let (reply, receiver) = oneshot::channel();
    host.commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: sha.map(str::to_owned),
            force: false,
            reply,
        }))
        .await
        .unwrap();
    receiver
}

async fn status(commands: &mpsc::Sender<ControlCommand>) -> StatusOutcome {
    let (reply, receiver) = oneshot::channel();
    commands
        .send(ControlCommand::Status(StatusRequest { reply }))
        .await
        .unwrap();
    timeout(Duration::from_secs(1), receiver)
        .await
        .expect("responsive status")
        .unwrap()
}

async fn wait_for_status(
    commands: &mpsc::Sender<ControlCommand>,
    condition: impl Fn(&StatusOutcome) -> bool,
) -> StatusOutcome {
    timeout(Duration::from_secs(2), async {
        loop {
            let current = status(commands).await;
            if condition(&current) {
                return current;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("supervisor did not reach the expected state")
}

fn normal() -> ScriptFn {
    scripted_worker(Vec::new(), Arc::new(AtomicU64::new(0)), "normal")
}

#[tokio::test]
async fn startup_fingerprint_keeps_stdio_live_and_avoids_reloading_the_same_build() {
    struct SlowHash {
        worker: MockSpawner,
        entered: CancellationToken,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl WorkerSpawner for SlowHash {
        fn spawn_worker(&self) -> Pin<Box<dyn Future<Output = io::Result<WorkerIo>> + Send + '_>> {
            self.worker.spawn_worker()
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
    let response = reload(&host, Some("CURRENT")).await;
    assert_eq!(status(&host.commands).await.state, "checking_hash");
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

#[tokio::test]
async fn slow_recovery_serves_status_and_hands_off_queued_requests_before_eof() {
    let entered = CancellationToken::new();
    let release = CancellationToken::new();
    let started = entered.clone();
    let permit = release.clone();
    let slow: ScriptFn = Arc::new(move |pid, input, mut output| {
        let permit = permit.clone();
        let started = started.clone();
        Box::pin(async move {
            let mut lines = BufReader::new(input).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let probe: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(probe["id"], "__agyrs_sup_ping");
            started.cancel();
            permit.cancelled().await;
            let pong = json!({"id":probe["id"], "result":{}});
            write_framed(&mut output, WireFormat::Ndjson, pong.to_string())
                .await
                .unwrap();
            // Only the surviving queued ping may follow the handshake. In particular,
            // draining after EOF must not unpause this worker's IPC endpoint.
            let line = lines.next_line().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "ping");
            assert_eq!(request["id"], 3);
            let reply = json!({"id":3, "result":{"pid":pid}});
            write_framed(&mut output, WireFormat::Ndjson, reply.to_string())
                .await
                .unwrap();
            assert!(lines.next_line().await.unwrap().is_none());
        })
    });
    let crashed = scripted_worker(Vec::new(), Arc::new(AtomicU64::new(0)), "crash_on_call");
    let mut spawner = MockSpawner::new(vec![Ok((1, None, crashed)), Ok((2, None, slow))]);
    spawner.ipc_starts_paused = true;
    let mut host = ProxyHost::start(Arc::new(spawner)).await;
    host.writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}\n")
        .await
        .unwrap();
    timeout(Duration::from_secs(2), entered.cancelled())
        .await
        .unwrap();
    assert_eq!(status(&host.commands).await.state, "recovering");
    assert_eq!(
        read_host_msg(&mut host.reader, WireFormat::Ndjson).await["error"]["code"],
        -32603
    );

    for frame in [
        json!({"id":2, "method":"ping"}),
        json!({"method":"notifications/cancelled", "params":{"requestId":2}}),
        json!({"id":3, "method":"ping"}),
    ] {
        write_framed(&mut host.writer, WireFormat::Ndjson, frame.to_string())
            .await
            .unwrap();
    }
    host.writer.shutdown().await.unwrap();
    // EOF is an ordering barrier: all three frames have been classified while the
    // recovery handshake is still blocked. The cancelled request must not reach W2.
    timeout(Duration::from_secs(1), host.commands.closed())
        .await
        .unwrap();
    release.cancel();
    let reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(reply["id"], 3);
    assert_eq!(reply["result"]["pid"], 2);
    host.close().await;
}

#[tokio::test]
async fn broken_first_handoff_spends_the_same_budget_as_the_slow_handshake() {
    let probing = CancellationToken::new();
    let release = CancellationToken::new();
    let entered = probing.clone();
    let permit = release.clone();
    let candidate: ScriptFn = Arc::new(move |pid, input, mut output| {
        let entered = entered.clone();
        let permit = permit.clone();
        Box::pin(async move {
            let mut lines = BufReader::new(input).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let probe: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(probe["id"], "__agyrs_sup_ping");
            if pid == 2 {
                entered.cancel();
                permit.cancelled().await;
                return; // First handshake fails after the host has queued its request.
            }
            // Make the next write deterministically fail before publishing a
            // successful handshake. Keep the reply bytes available to the proxy.
            drop(lines);
            let pong = json!({"id":probe["id"], "result":{}});
            write_framed(&mut output, WireFormat::Ndjson, pong.to_string())
                .await
                .unwrap();
        })
    });
    let crashed = scripted_worker(Vec::new(), Arc::new(AtomicU64::new(0)), "crash_on_call");
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((1, None, crashed)),
        Ok((2, None, Arc::clone(&candidate))),
        Ok((3, None, candidate)),
        Err(io::Error::other("last budgeted attempt")),
        Ok((5, None, normal())),
    ]));
    let mut host = ProxyHost::start(Arc::<MockSpawner>::clone(&spawner)).await;
    host.writer
        .write_all(b"{\"id\":1,\"method\":\"tools/call\"}\n")
        .await
        .unwrap();
    timeout(Duration::from_secs(2), probing.cancelled())
        .await
        .unwrap();
    let crashed = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(crashed["id"], 1);
    assert_eq!(crashed["error"]["code"], -32603);
    host.writer
        .write_all(b"{\"id\":2,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    wait_for_status(&host.commands, |s| {
        s.state == "recovering" && s.queued_frames == 1
    })
    .await;
    release.cancel();
    let queued = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(queued["id"], 2);
    assert_eq!(queued["error"]["code"], -32603);
    let error = timeout(Duration::from_secs(2), host.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("failed 3 times"), "{error}");
    assert!(
        error.to_string().contains("last budgeted attempt"),
        "{error}"
    );
    assert_eq!(
        spawner.scripts.lock().len(),
        1,
        "fourth candidate must not start"
    );
}

#[tokio::test]
async fn script_panic_during_teardown_is_returned_to_the_test() {
    let script: ScriptFn = Arc::new(|_, input, output| {
        Box::pin(async move {
            let _keep_open = output;
            let mut lines = BufReader::new(input).lines();
            assert!(lines.next_line().await.unwrap().is_none());
            panic!("script assertion reached after EOF");
        })
    });
    let mut host = ProxyHost::start(Arc::new(MockSpawner::new(vec![Ok((1, None, script))]))).await;
    host.writer.shutdown().await.unwrap();
    let err = timeout(Duration::from_secs(2), host.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("script assertion reached after EOF"),
        "{err}"
    );
}

#[tokio::test]
async fn supervisor_shutdown_keeps_the_retired_workers_original_drain_window() {
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((1, None, normal())),
        Ok((2, None, normal())),
    ]));
    let mut old = spawner.spawn_worker().await.unwrap();
    let draining = CancellationToken::new();
    let release = CancellationToken::new();
    let completed = CancellationToken::new();
    let entered = draining.clone();
    let permit = release.clone();
    let finished = completed.clone();
    let shutdown = old.shutdown;
    old.shutdown = Box::pin(async move {
        shutdown.await;
        entered.cancel();
        permit.cancelled().await;
        finished.cancel();
    });
    let (mut input, server) = tokio::io::duplex(1024);
    let (commands, receiver) = mpsc::channel(2);
    let mut task = tokio::spawn(run_proxy(
        BufReader::new(server),
        tokio::io::sink(),
        spawner,
        old,
        None,
        receiver,
        CancellationToken::new(),
    ));
    let (reply, result) = oneshot::channel();
    commands
        .send(ControlCommand::Reload(ReloadRequest {
            expected_sha256: None,
            force: true,
            reply,
        }))
        .await
        .unwrap();
    assert_eq!(result.await.unwrap().new_worker_pid, Some(2));
    timeout(Duration::from_secs(2), draining.cancelled())
        .await
        .unwrap();
    input.shutdown().await.unwrap();
    timeout(Duration::from_secs(1), commands.closed())
        .await
        .unwrap();
    // The retired worker still owns the cancellation/rollback phase after 3 seconds.
    assert!(
        timeout(Duration::from_millis(3200), &mut task)
            .await
            .is_err()
    );
    release.cancel();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(completed.is_cancelled());
}

#[tokio::test]
async fn simultaneous_waiters_validate_their_own_sha_before_reporting_success() {
    let probing = CancellationToken::new();
    let release = CancellationToken::new();
    let started = probing.clone();
    let permit = release.clone();
    let old: ScriptFn = Arc::new(move |_, input, mut output| {
        let started = started.clone();
        let permit = permit.clone();
        Box::pin(async move {
            let mut lines = BufReader::new(input).lines();
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            started.cancel();
            permit.cancelled().await;
            let response = json!({"id":request["id"], "result":{"active_jobs":0}});
            write_framed(&mut output, WireFormat::Ndjson, response.to_string())
                .await
                .unwrap();
            assert!(lines.next_line().await.unwrap().is_none());
        })
    });
    let host = ProxyHost::start(Arc::new(MockSpawner::new(vec![
        Ok((1, Some("old".into()), old)),
        Ok((2, Some("new".into()), normal())),
        Ok((3, Some("wrong".into()), normal())),
    ])))
    .await;
    let first = reload(&host, Some("NEW")).await;
    timeout(Duration::from_secs(2), probing.cancelled())
        .await
        .unwrap();
    let second = reload(&host, Some("other")).await;
    assert_eq!(status(&host.commands).await.state, "probing_drain");
    release.cancel();
    let success = first.await.unwrap();
    assert!(success.ok);
    assert_eq!(success.requested_sha.as_deref(), Some("NEW"));
    assert_eq!(success.active_sha.as_deref(), Some("new"));
    let mismatch = second.await.unwrap();
    assert!(!mismatch.ok);
    assert_eq!(mismatch.status, "failed");
    assert_eq!(mismatch.requested_sha.as_deref(), Some("other"));
    assert_eq!(mismatch.active_sha.as_deref(), Some("new"));
    let unchanged = reload(&host, Some("new")).await.await.unwrap();
    assert_eq!(unchanged.status, "unchanged");
    let rejected = reload(&host, Some("missing")).await.await.unwrap();
    assert!(!rejected.ok);
    assert_eq!(rejected.active_sha.as_deref(), Some("new"));
    assert_eq!(status(&host.commands).await.worker_pid, 2);
    host.close().await;
}

#[tokio::test]
async fn only_activated_workers_open_ipc_on_startup_reload_and_recovery() {
    let changes = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&changes);
    let script: ScriptFn = Arc::new(move |pid, input, mut output| {
        let recorded = Arc::clone(&recorded);
        Box::pin(async move {
            let mut paused = true;
            let mut handshaken = pid == 1;
            let mut lines = BufReader::new(input).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                let id = &frame["id"];
                let result = match frame["method"].as_str().unwrap() {
                    WORKER_IPC_PAUSE => {
                        assert!(handshaken, "IPC changed during handshake for {pid}");
                        paused = frame["params"]["paused"].as_bool().unwrap();
                        recorded.lock().push((pid, paused));
                        continue;
                    }
                    "ping" if id == "__agyrs_sup_ping" => {
                        assert!(paused);
                        if pid == 2 {
                            return; // Handshake failure.
                        }
                        handshaken = true;
                        json!({})
                    }
                    "agyrs/drainStatus" => json!({"active_jobs":0, "ipc_paused":paused}),
                    "tools/call" if pid == 4 => {
                        assert!(!paused);
                        return;
                    }
                    "ping" => {
                        assert!(!paused);
                        json!({"pid":pid})
                    }
                    other => panic!("unexpected worker method: {other}"),
                };
                let reply = json!({"id":id,"result":result});
                write_framed(&mut output, WireFormat::Ndjson, reply.to_string())
                    .await
                    .unwrap();
            }
        })
    });
    let mut spawner = MockSpawner::new(vec![
        Ok((1, Some("old".into()), Arc::clone(&script))),
        Ok((2, Some("new".into()), Arc::clone(&script))),
        Ok((3, Some("wrong".into()), Arc::clone(&script))),
        Ok((4, Some("new".into()), Arc::clone(&script))),
        Ok((5, Some("new".into()), script)),
    ]);
    spawner.ipc_starts_paused = true;
    let mut host = ProxyHost::start(Arc::new(spawner)).await;
    for expected in ["failed", "failed", "reloaded"] {
        let outcome = timeout(Duration::from_secs(2), reload(&host, Some("new")).await)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.status, expected, "{outcome:?}");
    }
    host.writer
        .write_all(b"{\"id\":1,\"method\":\"tools/call\"}\n")
        .await
        .unwrap();
    let crashed = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(crashed["error"]["code"], -32603);
    wait_for_status(&host.commands, |s| {
        s.worker_pid == 5 && s.state == "running"
    })
    .await;
    host.writer
        .write_all(b"{\"id\":2,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    let reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
    assert_eq!(reply["result"]["pid"], 5);
    host.close().await;
    assert_eq!(
        *changes.lock(),
        vec![
            (1, false),
            (1, true),
            (1, false), // Failed handshake.
            (1, true),
            (1, false), // SHA mismatch.
            (1, true),
            (4, false), // Committed reload.
            (5, false), // Recovery.
        ]
    );
}

#[tokio::test]
async fn ipc_pause_rechecks_late_admission_and_resumes_after_busy_or_failed_swap() {
    let (changes, mut events) = mpsc::channel(8);
    let old: ScriptFn = Arc::new(move |_, input, mut output| {
        let changes = changes.clone();
        Box::pin(async move {
            let mut lines = BufReader::new(input).lines();
            let mut paused = false;
            let mut late_call = true;
            while let Some(line) = lines.next_line().await.unwrap() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                if frame["method"] == WORKER_IPC_PAUSE {
                    paused = frame["params"]["paused"].as_bool().unwrap();
                    changes.send(paused).await.unwrap();
                    continue;
                }
                assert_eq!(frame["method"], "agyrs/drainStatus");
                let busy = paused && std::mem::take(&mut late_call);
                let reply = json!({"id":frame["id"], "result":{
                    "active_jobs":0, "running_ipc":u64::from(busy), "ipc_paused":paused
                }});
                write_framed(&mut output, WireFormat::Ndjson, reply.to_string())
                    .await
                    .unwrap();
            }
        })
    });
    let host = ProxyHost::start(Arc::new(MockSpawner::new(vec![
        Ok((1, None, old)),
        Err(io::Error::other("candidate unavailable")),
        Ok((3, None, normal())),
    ])))
    .await;
    for expected in ["deferred", "failed", "reloaded"] {
        let result = timeout(Duration::from_secs(2), reload(&host, None).await)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.status, expected, "{result:?}");
        assert_eq!(events.recv().await, Some(true));
        if expected != "reloaded" {
            assert_eq!(
                timeout(Duration::from_secs(1), events.recv())
                    .await
                    .unwrap(),
                Some(false)
            );
            assert_eq!(status(&host.commands).await.worker_pid, 1);
        }
    }
    assert_eq!(status(&host.commands).await.worker_pid, 3);
    host.close().await;
}
