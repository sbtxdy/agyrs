use super::index::{Definitions, Lookup};
use super::wire::{Frame, checked};
use super::*;
use agyrs_core::workspace::WorkspaceEngine;
use serde_json::json;
use std::fs;

#[test]
fn semantic_refs_broker_requires_the_resolved_source_revision() {
    let mut op = json!({"References": {
        "position": [0, 9], "include_declaration": true, "budget": Duration::from_secs(5)
    }});
    assert!(
        serde_json::from_value::<Semantic>(op.clone()).is_err(),
        "unbound cursor accepted"
    );
    op["References"]["revision"] = json!(agyrs_core::rev::content_rev("function foo() {}\n"));
    let request = serde_json::from_value::<Semantic>(op.clone()).unwrap();
    assert_eq!(json!(request), op);
}

#[test]
fn closed_protocol_rejects_commands_edits_and_unknown_fields() {
    for query in [
        json!({"Exec":{"command":"echo"}}),
        json!({"ApplyEdits":{}}),
        json!({"Semantic":{"request":"Rename"}}),
        json!({"InvalidatePaths":{"paths":[],"created":[],"command":"extra"}}),
    ] {
        let raw = json!({"root":"C:/workspace", "query":query});
        assert!(serde_json::from_value::<Frame>(raw).is_err());
    }
    let root = std::env::current_dir().expect("cwd");
    assert!(checked(&root, &root.join("../outside")).is_none());
    assert!(checked(&root, Path::new("relative")).is_none());
}

#[tokio::test]
async fn only_resident_requests_are_eligible() {
    assert!(RESIDENT.try_with(|_| ()).is_err());
    resident_call(async {
        assert!(RESIDENT.try_with(|_| ()).is_ok());
        assert!(
            tokio::spawn(async { RESIDENT.try_with(|_| ()).is_err() })
                .await
                .expect("join")
        );
    })
    .await;
    assert!(RESIDENT.try_with(|_| ()).is_err());
}

#[tokio::test]
async fn only_ipc_write_entries_get_resident_invalidation_scope() {
    for name in crate::ipc::ipc_forwardable_tools() {
        let resident = ipc_call(name, async { RESIDENT.try_with(|_| ()).is_ok() }).await;
        assert_eq!(
            resident,
            matches!(
                *name,
                "apply_edits" | "rename_symbol" | "code_actions" | "checkpoint"
            ),
            "{name}"
        );
        assert!(RESIDENT.try_with(|_| ()).is_err());
    }
}

#[test]
fn invalidation_frames_keep_each_declared_roots_changes_private() {
    let first = PathBuf::from("C:/ws/first");
    let second = PathBuf::from("C:/ws/second");
    let paths = [first.join("src/a.ts"), second.join("b.ts")];
    let created = &paths[1..];
    for (root, changed, new) in [
        (&first, &paths[..1], &paths[..0]),
        (&second, &paths[1..], created),
    ] {
        let frame = invalidation_frame(root.clone(), &paths, created).expect("changed root");
        assert_eq!(
            json!(frame),
            json!({
                "root": root,
                "query": {"InvalidatePaths": {"paths": changed, "created": new}}
            })
        );
    }
    assert!(invalidation_frame(PathBuf::from("C:/ws/other"), &paths, created).is_none());
}

#[tokio::test]
async fn status_distinguishes_a_cold_broker_from_a_delayed_or_timed_out_reply() {
    let root = std::env::temp_dir().join(super::super::generate_session_token());
    let endpoint = BrokerPipe::new(&root).expect("endpoint");
    let budget = Duration::from_secs(2);
    assert!(matches!(probe_status(&root, budget).await, Ok(None)));

    let listener = endpoint.listen(true).expect("listen");
    let serve = async {
        listener.connect().await.unwrap();
        let mut reader = BufReader::new(listener);
        let request = read_bounded_ndjson_line_buf(&mut reader, MAX_IPC_FRAME_BYTES)
            .await
            .unwrap()
            .unwrap();
        let frame: Frame = serde_json::from_str(&request).unwrap();
        assert!(matches!(frame.query, Query::Status));
        sleep(Duration::from_millis(300)).await;
        // Older brokers do not include the configuration transition flag.
        let response = json!({"servers": [], "lookups": 0, "pid": 123});
        write_ndjson_value(reader.get_mut(), &response)
            .await
            .unwrap();
        reader
    };
    let (reply, _socket) = tokio::join!(probe_status(&root, budget), serve);
    let status = reply.unwrap().unwrap();
    assert_eq!(status.pid, 123);
    assert!(!status.updating);
    let _silent = endpoint.listen(false).unwrap();
    assert!(matches!(
        probe_status(&root, Duration::from_millis(50)).await,
        Err("timed out")
    ));
}

#[tokio::test]
async fn invalidation_retries_busy_listener_and_requires_an_ack() {
    let root = std::env::temp_dir().join(super::super::generate_session_token());
    let endpoint = BrokerPipe::new(&root).expect("endpoint");
    let frame = || Frame {
        root: root.clone(),
        query: Query::InvalidatePaths {
            paths: vec![root.join("lib.rs")],
            created: Vec::new(),
        },
    };
    assert!(
        invalidate_root(frame()).await,
        "missing broker needs no flush"
    );
    let busy = endpoint.listen(true).expect("initial listener");
    let _occupied = endpoint.open().expect("occupy listener");
    busy.connect().await.expect("connected");
    assert_eq!(endpoint.open().expect_err("busy").raw_os_error(), Some(231));

    for ack in [true, false] {
        let delivery = invalidate_root(frame());
        tokio::pin!(delivery);
        assert!(
            timeout(Duration::from_millis(30), &mut delivery)
                .await
                .is_err()
        );
        let respond = async {
            let listener = endpoint.listen(false).expect("next instance");
            listener.connect().await.expect("connected");
            let mut reader = BufReader::new(listener);
            let request = read_bounded_ndjson_line_buf(&mut reader, MAX_IPC_FRAME_BYTES)
                .await
                .expect("frame")
                .expect("request");
            assert_eq!(
                serde_json::from_str::<Value>(&request).expect("json"),
                json!(frame())
            );
            write_ndjson_value(reader.get_mut(), &json!(ack))
                .await
                .expect("reply");
            reader
        };
        let (confirmed, _socket) = timeout(Duration::from_secs(3), async {
            tokio::join!(delivery, respond)
        })
        .await
        .expect("delivery after busy listener");
        assert_eq!(confirmed, ack);
    }
}

#[test]
fn shared_index_reuses_content_and_recovers_after_missed_invalidation() {
    let root = std::env::temp_dir().join(format!(
        "broker-index-{}",
        super::super::generate_session_token()
    ));
    fs::create_dir_all(root.join(".git")).expect("create workspace");
    let outer = canonicalize_best_effort(&root);
    let root = outer.join("nested");
    fs::create_dir(&root).expect("nested workspace");
    fs::write(outer.join("outside.rs"), "pub fn alpha() {}\n").expect("outside workspace");
    let file = root.join("lib.rs");
    fs::write(&file, "pub fn alpha() {}\n").expect("seed file");
    let lookup = |symbol: &str| {
        let query = Lookup::Definitions {
            symbol: symbol.into(),
            caller_name: None,
        };
        let value = index::lookup(&root, query, Duration::from_secs(10)).expect("shared query");
        let Definitions { rows, partial, .. } =
            serde_json::from_value(value).expect("definition rows");
        assert!(!partial);
        rows.len()
    };
    assert_eq!(lookup("alpha"), 1);
    let repo = WorkspaceEngine::global()
        .get_tracked_repo(&root)
        .expect("warm repository");
    let cached = || {
        repo.read_state().files[0]
            .text
            .clone()
            .expect("cached text")
    };
    let first = cached();
    assert_eq!(lookup("alpha"), 1);
    assert!(Arc::ptr_eq(&first, &cached()));
    let modified = fs::metadata(&file)
        .expect("metadata")
        .modified()
        .expect("mtime");
    fs::write(&file, "pub fn bravo() {}\n").expect("replace same length");
    fs::File::options()
        .write(true)
        .open(&file)
        .expect("open")
        .set_modified(modified)
        .expect("restore mtime");
    assert_eq!(lookup("bravo"), 1);
    assert_eq!(lookup("alpha"), 0);
    assert!(!Arc::ptr_eq(&first, &cached()));
    repo.stop_watcher();
    fs::remove_dir_all(&outer).expect("cleanup");
}
