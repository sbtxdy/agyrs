//! Host output backpressure during worker EOF, recovery and circuit breaking.

use super::*;
use tokio::io::AsyncReadExt;

#[tokio::test]
async fn full_host_writer_keeps_control_and_worker_eof_live_and_preserves_fifo() {
    let worker_closed = CancellationToken::new();
    let saw_eof = worker_closed.clone();
    let emitted = CancellationToken::new();
    let sent = emitted.clone();
    let script: ScriptFn = Arc::new(move |_, input, mut output| {
        let saw_eof = saw_eof.clone();
        let sent = sent.clone();
        Box::pin(async move {
            let mut lines = BufReader::new(input).lines();
            let _ = lines.next_line().await.unwrap().unwrap();
            for index in 0..24 {
                let frame = json!({"method":"notifications/progress", "params":{"i":index}});
                write_framed(&mut output, WireFormat::Ndjson, frame.to_string())
                    .await
                    .unwrap();
            }
            sent.cancel();
            assert!(lines.next_line().await.unwrap().is_none());
            saw_eof.cancel();
            write_framed(
                &mut output,
                WireFormat::Ndjson,
                json!({"id":1, "result":"rolled back"}).to_string(),
            )
            .await
            .unwrap();
        })
    });
    let spawner = Arc::new(MockSpawner::new(vec![Ok((1, None, script))]));
    let worker = spawner.spawn_worker().await.unwrap();
    let (mut host_input, input) = tokio::io::duplex(256);
    let (output, mut host_output) = tokio::io::duplex(1);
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
    host_input
        .write_all(b"{\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"apply_edits\"}}\n")
        .await
        .unwrap();
    timeout(Duration::from_secs(2), emitted.cancelled())
        .await
        .unwrap();
    let mut first = [0u8; 1];
    timeout(Duration::from_secs(2), host_output.read_exact(&mut first))
        .await
        .unwrap()
        .unwrap();
    let full = wait_for_status(&commands, |s| s.output_capacity == 0).await;
    assert_eq!(full.running_foreground, Some(1));
    host_input.shutdown().await.unwrap();
    timeout(Duration::from_secs(1), worker_closed.cancelled())
        .await
        .expect("worker must receive EOF despite blocked host stdout");
    let mut reader = BufReader::new(first.as_slice().chain(host_output));
    for index in 0..24 {
        let frame = read_host_msg(&mut reader, WireFormat::Ndjson).await;
        assert_eq!(frame["params"]["i"], index);
    }
    let reply = read_host_msg(&mut reader, WireFormat::Ndjson).await;
    assert_eq!(reply["result"], "rolled back");
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn crashed_worker_can_recover_with_a_full_writer_and_an_open_unread_host() {
    // No preceding frames exercises the 18th error. A progress burst exercises
    // reader EOF, including a burst that fills the worker channel as well.
    for progress_count in [0, 24, 55] {
        let crash = CancellationToken::new();
        let release = crash.clone();
        let old: ScriptFn = Arc::new(move |_, input, mut output| {
            let release = release.clone();
            Box::pin(async move {
                let mut lines = BufReader::new(input).lines();
                for id in 1..=24 {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let frame: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(frame["id"], id);
                }
                for index in 0..progress_count {
                    let frame = json!({"method":"notifications/progress", "params":{"i":index}});
                    write_framed(&mut output, WireFormat::Ndjson, frame.to_string())
                        .await
                        .unwrap();
                }
                release.cancelled().await;
                if progress_count > 0 {
                    // A genuine reply behind the blocked output must precede the
                    // failure batch, and must never get a second, synthetic reply.
                    output
                        .write_all(b"{\"id\":1,\"result\":true}\n")
                        .await
                        .unwrap();
                }
            })
        });
        let spawner = Arc::new(MockSpawner::new(vec![
            Ok((1, None, old)),
            Ok((2, None, normal())),
        ]));
        let mut host = ProxyHost::with_buffer(spawner, 1).await;
        for id in 1..=24 {
            let request = json!({"id":id, "method":"ping"});
            write_framed(&mut host.writer, WireFormat::Ndjson, request.to_string())
                .await
                .unwrap();
        }
        wait_for_status(&host.commands, |s| {
            s.running_foreground == Some(24) && (progress_count == 0 || s.output_capacity == 0)
        })
        .await;
        crash.cancel();
        // Keep both host ends open, without reading even the first byte until W2 is live.
        let live = wait_for_status(&host.commands, |s| {
            s.output_capacity == 0 && s.worker_pid == 2 && s.state == "running"
        })
        .await;
        assert_eq!(live.running_foreground, Some(0));
        for index in 0..progress_count {
            let frame = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
            assert_eq!(frame["params"]["i"], index);
        }
        let first_error: u64 = if progress_count > 0 {
            let frame = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
            assert_eq!(frame, json!({"id":1, "result":true}));
            2
        } else {
            1
        };
        let mut failed = Vec::new();
        for _ in first_error..=24 {
            let frame = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
            assert_eq!(frame["error"]["code"], -32603);
            failed.push(frame["id"].as_u64().unwrap());
        }
        failed.sort_unstable();
        assert_eq!(failed, (first_error..=24).collect::<Vec<_>>());
        host.writer
            .write_all(b"{\"id\":25,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let reply = read_host_msg(&mut host.reader, WireFormat::Ndjson).await;
        assert_eq!(reply["id"], 25);
        assert_eq!(reply["result"]["pid"], 2);
        host.close().await;
    }
}

#[tokio::test]
async fn full_writer_does_not_delay_the_recovery_circuit_breaker() {
    let old: ScriptFn = Arc::new(|_, input, output| {
        Box::pin(async move {
            let _keep_open = output;
            let mut lines = BufReader::new(input).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let requests: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(requests.as_array().unwrap().len(), 24);
        })
    });
    let spawner = Arc::new(MockSpawner::new(vec![
        Ok((1, None, old)),
        Err(io::Error::other("first")),
        Err(io::Error::other("second")),
        Err(io::Error::other("third")),
        Ok((5, None, normal())),
    ]));
    let mut host = ProxyHost::with_buffer(Arc::<MockSpawner>::clone(&spawner), 1).await;
    let batch: Vec<_> = (1..=24)
        .map(|id| json!({"id":id,"method":"ping"}))
        .collect();
    write_framed(
        &mut host.writer,
        WireFormat::Ndjson,
        Value::Array(batch).to_string(),
    )
    .await
    .unwrap();
    // Even the terminal error path must finish its bounded output drain without EOF.
    let err = timeout(Duration::from_secs(4), host.task)
        .await
        .expect("circuit breaker and writer drain")
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(err.to_string().contains("output drain"), "{err}");
    assert_eq!(
        spawner.scripts.lock().len(),
        1,
        "exactly three recovery attempts"
    );
}
