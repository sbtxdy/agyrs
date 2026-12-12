use super::verification::{Summary, TestEvidence};
use super::*;
use agyrs_core::rev::sha256_hex;
use std::path::PathBuf;

fn evidence(files: &[(&str, &str)]) -> WorktreeEvidence {
    WorktreeEvidence {
        files: files
            .iter()
            .map(|(path, content)| (path.to_string(), sha256_hex(content.as_bytes())))
            .collect(),
        head: Some("commit".into()),
        ..Default::default()
    }
}

fn journal(start: &WorktreeEvidence) -> CheckpointEvidence {
    CheckpointEvidence {
        root: PathBuf::from("workspace"),
        session_key: "one".into(),
        anchor: 2,
        timestamp: Some(11),
        baseline: serde_json::to_vec(start).ok(),
        verification: None,
        events: Vec::new(),
        partial: false,
    }
}

fn event(id: u64, path: &str, before: &str, after: &str) -> JournalEvent {
    JournalEvent {
        transaction: id,
        source: JournalSource::Apply,
        path: path.into(),
        renamed_from: None,
        before: Some(sha256_hex(before.as_bytes())),
        after: Some(sha256_hex(after.as_bytes())),
    }
}

#[test]
fn separates_dirty_files_between_and_after_transaction_drift_from_recorded_edits() {
    let mut mark = evidence(&[("dirty", "user"), ("before", "one"), ("side", "x")]);
    mark.dirty.insert("dirty".into(), "modified_bytes".into());
    let mut tx = journal(&mark);
    tx.events = vec![
        event(3, "dirty", "user", "task"),
        event(4, "before", "unrecorded", "task"),
        event(5, "dirty", "between", "fixed"),
    ];
    let now = evidence(&[
        ("dirty", "after"),
        ("before", "task"),
        ("side", "y"),
        ("added", "new"),
    ]);
    let out = render(&tx, "task", &now, None, 16_384);
    let data = out.structured_content.expect("structured evidence");
    assert_eq!(data["pre_existing"][0]["path"], "dirty");
    assert_eq!(
        data["transactions"].as_array().expect("transactions").len(),
        3
    );
    let external = data["external"].as_array().expect("external evidence");
    for (path, stage) in [
        ("added", "outside_journal"),
        ("side", "outside_journal"),
        ("dirty", "between_tx"),
        ("dirty", "after_last_tx"),
        ("before", "before_first_tx"),
    ] {
        assert!(
            external
                .iter()
                .any(|row| row["path"] == path && row["stage"] == stage)
        );
    }
    assert_eq!(data["net"][0]["status"], "unknown");
    assert_eq!(data["complete"], false);
    assert_eq!(data["verify_delta"], "unavailable");
    assert!(out.text.contains("[partial]"));
}

#[test]
fn omitted_before_image_or_incomplete_journal_never_creates_external_attribution() {
    let state = evidence(&[]);
    let mut tx = journal(&state);
    let mut removed = event(3, ".env", "private", "");
    removed.after = None;
    tx.events.push(removed);
    let output = render(&tx, "task", &state, None, 9800)
        .structured_content
        .expect("receipt");
    assert_eq!(output["complete"], false);
    assert_eq!(output["external"], json!([]));
    assert_eq!(output["unknown"][0]["path"], ".env");
    tx.partial = true;
    let now = evidence(&[("new", "task")]);
    let output = render(&tx, "task", &now, None, 9800)
        .structured_content
        .expect("receipt");
    assert_eq!(output["complete"], false);
    assert_eq!(output["external"], json!([]));
}

#[cfg(windows)]
#[test]
fn case_only_rename_has_one_path_and_no_unrecorded_edits() {
    let mut tx = journal(&evidence(&[("Foo.ts", "same")]));
    let mut renamed = event(3, "foo.ts", "same", "same");
    renamed.renamed_from = Some("Foo.ts".into());
    tx.events.push(renamed);
    let output = render(&tx, "task", &evidence(&[("foo.ts", "same")]), None, 9800)
        .structured_content
        .expect("receipt");
    assert_eq!(output["external"], json!([]));
    assert_eq!(output["net"], json!([{"path":"foo.ts","status":"renamed"}]));
}

#[test]
fn rollback_net_is_unchanged_and_no_mark_cannot_prove_initial_inventory() {
    let state = evidence(&[("file", "seed")]);
    let mut tx = journal(&state);
    tx.events = vec![
        event(3, "file", "seed", "modified"),
        event(4, "file", "modified", "seed"),
    ];
    tx.events[1].source = JournalSource::Rollback;
    let data = render(&tx, "task", &state, None, 9800)
        .structured_content
        .expect("receipt");
    assert_eq!(data["transactions"][1]["source"], "rollback");
    assert_eq!(data["net"][0]["status"], "unchanged");
    assert_eq!(data["complete"], true);
    tx.baseline = None;
    let data = render(&tx, "initial", &state, None, 9800)
        .structured_content
        .expect("receipt");
    assert_eq!(data["complete"], false);
    assert_eq!(data["pre_existing"], json!([]));
    assert_eq!(data["verify_delta"], "unavailable");
}

#[test]
fn large_result_stays_inside_wire_budget_with_explicit_omission_count() {
    let state = evidence(&[("file", "seed")]);
    let mut tx = journal(&state);
    for id in 3..300 {
        tx.events.push(event(id, "file", "seed", "seed"));
    }
    let receipt = render(&tx, "task", &state, None, 4096);
    let data = receipt
        .structured_content
        .as_ref()
        .expect("structured result");
    assert_eq!(data["complete"], false);
    assert!(data["omitted"].as_u64().is_some_and(|count| count > 0));
    assert_eq!(
        receipt,
        agyrs_core::budget::clamp_tool_output_to_wire_bytes(receipt.clone(), 4096)
    );
}

struct Provider(Identity);

impl DeltaSource for Provider {
    fn lookup(&self, _: &Identity) -> Option<(Identity, Summary)> {
        Some((
            self.0.clone(),
            Summary {
                new: 1,
                resolved: 2,
                existing: 3,
                tests: TestEvidence::Zero,
                complete: false,
            },
        ))
    }
}

#[test]
fn consumes_only_server_evidence_bound_to_workspace_session_mark_and_source() {
    let start = evidence(&[("file", "seed")]);
    let tx = journal(&start);
    let key = Identity::bind(&tx, "task", &start).expect("identity");
    let source = Provider(key);
    let read = |tx: &CheckpointEvidence, target: &str, now: &WorktreeEvidence| {
        let output = render(tx, target, now, Some(&source), 9800);
        output.structured_content.expect("receipt")["verify_delta"].clone()
    };
    assert_eq!(
        read(&tx, "task", &start),
        json!({"new":1,"resolved":2,"existing":3,"tests":"zero","complete":false})
    );
    assert_eq!(read(&tx, "other", &start), "unavailable");
    assert_eq!(
        read(&tx, "task", &evidence(&[("file", "changed")])),
        "unavailable"
    );
    let mut other = journal(&start);
    other.session_key = "two".into();
    assert_eq!(read(&other, "task", &start), "unavailable");
    other = journal(&start);
    other.root = PathBuf::from("other");
    assert_eq!(read(&other, "task", &start), "unavailable");
    other = journal(&start);
    other.timestamp = Some(99);
    assert_eq!(read(&other, "task", &start), "unavailable");
    other = journal(&start);
    other.partial = true;
    assert_eq!(read(&other, "task", &start), "unavailable");
    for tests in ["ran", "zero", "not_run", "unknown", "fake"] {
        let summary = json!({"new":0,"resolved":0,"existing":0,"tests":tests,"complete":true});
        assert_eq!(
            serde_json::from_value::<Summary>(summary).is_ok(),
            tests != "fake"
        );
    }
    assert!(
        serde_json::from_value::<Summary>(
            json!({"new":-1,"resolved":0,"existing":0,"tests":"ran","complete":true})
        )
        .is_err()
    );
}

#[tokio::test]
async fn rejects_client_supplied_verification_and_cancellation_before_access() {
    let config = ToolRuntimeConfig::default();
    let out = run_changes(
        json!({"verify_delta":{"new":0}}),
        Path::new("."),
        config,
        ToolCallOverrides::default(),
        true,
    )
    .await;
    assert!(out.is_error && out.text.contains("verify_delta"));
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let out = run_changes(
        json!({}),
        Path::new("."),
        config,
        ToolCallOverrides {
            cancel: Some(cancel),
            ..Default::default()
        },
        true,
    )
    .await;
    assert!(out.is_error && out.text.contains("cancelled"));
}
