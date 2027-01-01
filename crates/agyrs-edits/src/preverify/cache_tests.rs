use super::*;
use crate::commit::transaction::commit_planned_writes_checked;
use crate::parse::validation::prepare_batch_entries;
use crate::plan::planner::plan_batch_entries;
use crate::preverify::Spec;
use crate::tests::{TestDir, default_cfg};
use agyrs_core::rev::sha256_hex;
use serde_json::json;
use std::fs;

fn file(name: &str, before: &[u8], after: &[u8], target: bool) -> CheckedFile {
    CheckedFile {
        path: name.to_owned(),
        size: before.len() + after.len(),
        before: sha256_hex(before),
        after: Some(sha256_hex(after)),
        target,
    }
}

fn guard(root: &Path) -> Guard {
    Guard {
        root: root.to_owned(),
        identity: images::pin_workspace(root).expect("pin root").1,
        saved: Instant::now(),
        files: vec![
            file("subject.txt", b"before", b"after", true),
            file("check.mjs", b"check", b"check", false),
        ],
        tool: String::new(),
        dependencies: vec![root.join("check.mjs")],
        rejection: Arc::default(),
    }
}

#[test]
fn post_publish_drift_reverses_writes_without_overwriting_external_saves() {
    for changed in ["check.mjs", "subject.txt"] {
        let dir = TestDir::new("preverify-undo");
        let root = dir.path();
        fs::write(root.join("subject.txt"), b"before").expect("original");
        fs::write(root.join("other.txt"), b"before").expect("other");
        fs::write(root.join("check.mjs"), b"check").expect("dependency");
        let mut guard = guard(root);
        guard
            .files
            .push(file("other.txt", b"before", b"after", true));
        let args = json!({"edits":[
            {"path":"subject.txt","target":"before","replacement":"after"},
            {"path":"other.txt","target":"before","replacement":"after"}
        ]});
        let batch = prepare_batch_entries(&args, root, default_cfg()).expect("prepare");
        let (mut plans, errors) =
            plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
        assert!(errors.is_empty(), "{errors:?}");
        plan::binding::require_byte_cas(&mut plans);
        let cancel = CancellationToken::new();
        guard.check(false, &cancel).expect("original inputs");
        let err = commit_planned_writes_checked(&plans, &Default::default(), Some(&cancel), || {
            guard.check(true, &cancel).map_err(std::io::Error::other)?;
            fs::write(root.join(changed), b"manual")?;
            guard.check(true, &cancel).map_err(std::io::Error::other)
        })
        .expect_err("changed during publish");
        assert!(err.primary_message.contains(changed), "{err}");
        assert_eq!(
            err.rollback_failures.len(),
            usize::from(changed == "subject.txt")
        );
        assert_eq!(fs::read(root.join("other.txt")).expect("undone"), b"before");
        assert_eq!(fs::read(root.join(changed)).expect("external"), b"manual");
        if changed == "check.mjs" {
            assert_eq!(
                fs::read(root.join("subject.txt")).expect("undone"),
                b"before"
            );
        }
        assert_eq!(guard.rejection.lock().changed, [changed]);
    }
}

#[test]
fn preflight_drift_requires_the_same_authorized_workspace() {
    let dir = TestDir::new("preverify-preflight");
    let other = TestDir::new("preverify-new-root");
    let root = dir.path();
    let scope = images::Scope {
        identity: images::pin_workspace(root).expect("pin original").1,
        declared: true,
    };
    let files = [file("missing.txt", b"before", b"after", true)];
    let allowed = [root.to_owned()];
    let services = EditServices {
        checkpoint_roots: &allowed,
        ..EditServices::default()
    };
    assert_eq!(
        preflight_changes(root, scope, &files, services),
        ["missing.txt"]
    );
    assert!(preflight_changes(root, scope, &files, EditServices::default()).is_empty());
    let changed = images::Scope {
        identity: images::pin_workspace(other.path())
            .expect("pin replacement")
            .1,
        ..scope
    };
    assert!(preflight_changes(root, changed, &files, services).is_empty());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = EditServices {
        cancel: Some(&cancel),
        ..services
    };
    assert!(preflight_changes(root, scope, &files, cancelled).is_empty());
}

#[test]
fn expiry_while_waiting_for_locks_and_cancellation_reject_even_unchanged_files() {
    let dir = TestDir::new("preverify-expire");
    let root = dir.path();
    fs::write(root.join("subject.txt"), b"before").expect("original");
    fs::write(root.join("check.mjs"), b"check").expect("dependency");
    let mut guard = guard(root);
    let cancel = CancellationToken::new();
    guard.check(false, &cancel).expect("fresh");
    assert_eq!(guard.rejection.lock().status(), "blocked");
    guard.saved -= TTL;
    assert!(
        guard
            .check(false, &cancel)
            .expect_err("expired")
            .contains("expired")
    );
    assert_eq!(guard.rejection.lock().status(), "expired");
    guard.saved = Instant::now();
    cancel.cancel();
    assert!(
        guard
            .check(false, &cancel)
            .expect_err("cancelled")
            .contains("cancelled")
    );
}

#[test]
fn interrupted_publish_preserves_the_conflict_after_rolling_back_the_first_write() {
    let dir = TestDir::new("preverify-interrupt");
    let root = dir.path();
    for name in ["first.txt", "subject.txt"] {
        fs::write(root.join(name), b"before").expect("original");
    }
    fs::write(root.join("check.mjs"), b"check").expect("dependency");
    let mut guard = guard(root);
    guard
        .files
        .push(file("first.txt", b"before", b"after", true));
    let args = json!({"edits":[
        {"path":"first.txt","target":"before","replacement":"after"},
        {"path":"subject.txt","target":"before","replacement":"after"}
    ]});
    let batch = prepare_batch_entries(&args, root, default_cfg()).expect("prepare");
    let (mut plans, errors) =
        plan_batch_entries(&batch.all_entries, Default::default(), &Default::default());
    assert!(errors.is_empty(), "{errors:?}");
    plan::binding::require_byte_cas(&mut plans);
    let cancel = CancellationToken::new();
    guard.check(false, &cancel).expect("before publish");
    let err = crate::commit::transaction::commit_planned_writes_with_hook(&plans, |path| {
        if path.ends_with("subject.txt") {
            assert_eq!(fs::read(root.join("first.txt"))?, b"after");
            fs::write(path, b"manual")?;
        }
        Ok(())
    })
    .expect_err("external edit before second swap");
    assert!(err.rollback_failures.is_empty(), "{err}");
    guard.record_drift(&cancel, false);
    assert_eq!(guard.rejection.lock().status(), "stale");
    assert_eq!(guard.rejection.lock().changed, ["subject.txt"]);
    assert_eq!(
        fs::read(root.join("first.txt")).expect("restored"),
        b"before"
    );
    assert_eq!(
        fs::read(root.join("subject.txt")).expect("external"),
        b"manual"
    );
}

#[test]
fn truncated_proof_preserves_the_failure_and_recovery_takes_priority() {
    let mut proof = Proof::new(&Spec {
        test: "check.mjs".into(),
        inputs: vec!["check.mjs".into()],
        timeout_ms: 1000,
    });
    proof.status = "stale";
    proof.changed.push("subject.txt".into());
    proof.files = (0..24)
        .map(|index| file(&format!("{index}.txt"), b"original", b"edited", true))
        .collect();
    let mut output = agyrs_core::ToolOutput::err("rollback incomplete");
    output.structured_content = Some(json!({"effects":"partial"}));
    let output = proof.attach(output, None, false, 3000);
    let data = output.structured_content.expect("recovery receipt");
    assert_eq!(data["details_truncated"], true);
    assert_eq!(data["preverify"]["status"], "recovery_required");
    assert_eq!(data["preverify"]["changed"], json!(["subject.txt"]));
    assert!(data["preverify"]["baseline"].is_object());
    assert_eq!(data["preverify"]["files"], json!([]));
}

#[test]
fn insufficient_inline_budget_is_rejected_before_staging_or_running_checks() {
    let dir = TestDir::new("preverify-budget");
    let root = agyrs_core::paths::canonicalize_best_effort(dir.path());
    fs::write(root.join("check.mjs"), "throw new Error()").unwrap();
    let mut args = json!({
        "dry_run": true,
        "edits": [{"path":"new.txt","create":"new"}],
        "preverify": {"test":"check.mjs","inputs":["check.mjs"]}
    });
    let services = EditServices {
        mcp_response: true,
        ..Default::default()
    };
    let config = agyrs_core::ToolRuntimeConfig {
        inline_max_bytes: 1024,
        workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
        ..default_cfg()
    };
    let (_, mut state) = crate::preverify::open(&mut args, &root, config, services).unwrap();
    let batch = prepare_batch_entries(&args, &root, config).unwrap();
    let error = state
        .begin(&batch, false, services, config.inline_max_bytes)
        .err()
        .expect("reject before prepare");
    assert!(
        error.contains("AGYRS_MAX_INLINE_BYTES") && error.contains("limit 1024"),
        "{error}"
    );
    assert!(!root.join("new.txt").exists());
}

#[test]
fn cached_scope_is_single_use_and_enforces_expiry_count_and_byte_budgets() {
    let dir = TestDir::new("preverify-resident");
    let root = dir.path();
    let args = json!({"session_id":"one","edits":[{"path":"subject.txt","create":"body"}]});
    let batch = prepare_batch_entries(&args, root, default_cfg()).expect("prepare");
    let mut proof = Proof::new(&Spec {
        test: "check.mjs".into(),
        inputs: vec!["check.mjs".into()],
        timeout_ms: 1000,
    });
    let identity = images::pin_workspace(root).expect("root").1;
    let issue = |proof: &Proof, limit| {
        remember(
            &batch,
            images::Scope {
                identity,
                declared: false,
            },
            Vec::new(),
            &[],
            String::new(),
            proof,
            limit,
        )
    };
    let error = issue(&proof, 256).unwrap_err();
    assert!(error.contains("AGYRS_MAX_INLINE_BYTES"), "{error}");
    proof
        .files
        .push(file(&"x".repeat(MAX_EVIDENCE_BYTES), b"", b"", false));
    let error = issue(&proof, 65536).unwrap_err();
    assert!(
        error.contains("evidence") && error.contains("10000"),
        "{error}"
    );
    proof.files.clear();
    proof.files.push(file("big.txt", b"", b"", false));
    proof.files[0].size = BYTE_LIMIT;
    let error = issue(&proof, 9800).unwrap_err();
    assert!(error.contains("16 MiB"), "{error}");
    proof.files[0].size = 16;
    let ids: Vec<_> = (0..=MAX_CANDIDATES)
        .map(|_| issue(&proof, 9800).expect("remember"))
        .collect();
    assert!(cached_candidate_base(&ids[0]).is_none());
    let id = &ids[1];
    assert!(take(id, root, Some("two"), EditServices::default()).is_err());
    assert_eq!(
        cached_candidate_base(&id.to_ascii_uppercase()),
        Some(batch.canon_base.clone())
    );
    let consume = || take(id, root, Some("one"), EditServices::default()).is_ok();
    let first = std::thread::scope(|s| {
        let concurrent = s.spawn(consume);
        usize::from(consume()) + usize::from(concurrent.join().expect("consumer"))
    });
    assert_eq!(first, 1);
    assert!(!consume());
    let id = &ids[2];
    CANDIDATES
        .lock()
        .iter_mut()
        .find(|c| c.id == *id)
        .expect("live entry")
        .saved -= TTL;
    assert!(cached_candidate_base(id).is_none());
    CANDIDATES.lock().retain(|e| e.root != root);
}
