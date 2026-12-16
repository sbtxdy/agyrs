use super::index::{Definitions, Lookup};
use super::wire::{Frame, checked};
use super::*;
use agyrs_core::workspace::WorkspaceEngine;
use serde_json::json;
use std::fs;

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
        let (rows, partial): Definitions = serde_json::from_value(value).expect("definition rows");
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
