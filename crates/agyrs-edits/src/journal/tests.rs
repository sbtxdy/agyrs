use super::actions::mark_label_in_session;
use super::*;
use crate::lock_diagnostics::LockConflicts;
use crate::tests::{TestDir, isolated_plugin_data};
use crate::{LockDiagnostics, ToolRuntimeConfig};
use parking_lot::Mutex;
use proptest::prelude::*;
use serde_json::{Value, json};

fn cfg() -> ToolRuntimeConfig {
    ToolRuntimeConfig {
        workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
        ..Default::default()
    }
}
async fn checkpoint(root: &Path, args: Value) -> String {
    let out = run_checkpoint(args, root, cfg()).await;
    assert!(!out.is_error, "{}", out.text);
    out.text
}
async fn apply(root: &Path, edits: Value) -> String {
    let out = crate::run_apply_edits(json!({"edits":edits}), root, cfg()).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text
            .lines()
            .next()
            .is_some_and(|h| h.contains("[tx: t")),
        "{}",
        out.text
    );
    out.text
}

#[tokio::test]
async fn current_id_selects_only_matching_earlier_runs_and_rechecks_source() {
    let dir = TestDir::new("delta-selected");
    let root = dir.path();
    let mut current = String::new();
    for (cmd, count) in [("test", 7), ("build", 0), ("test", 3), ("lint", 0)] {
        let record = delta::Recording::begin(root, Some("select"), cmd, "bash", root)
            .await
            .expect("start");
        if count == 3 {
            current = record.id().to_string();
        }
        record
            .finish(agyrs_verify::delta::Observation {
                fingerprints: Default::default(),
                status: "passed",
                tests: "ran",
                test_count: Some(count),
                outcomes: Default::default(),
                error_labels: Vec::new(),
            })
            .await
            .expect("finish");
    }
    let selected =
        || delta::report_selected(root, Some("select"), None, None, Some(current.clone()));
    let result = selected().await.expect("report");
    assert_eq!(result.state, "compared");
    assert_eq!(result.test_count_drop, Some(4));
    assert_eq!(result.current.as_ref(), Some(&current));
    assert_eq!(
        delta::report_selected(root, Some("select"), None, None, Some("unknown".into()))
            .await
            .expect("unknown")
            .state,
        "current_not_found"
    );
    fs::write(root.join("drift.rs"), "fn drift() {}").expect("drift");
    let stale = selected().await.expect("stale");
    assert_eq!(stale.state, "stale");
    assert_eq!(stale.test_count_drop, None);
}

#[test]
fn failure_context_preserves_diagnostics_when_verification_history_is_corrupt() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    let workspace = std::env::temp_dir().join("workspace");
    fs::create_dir(&workspace).expect("create workspace");
    let root = agyrs_core::paths::canonicalize_best_effort(&workspace);
    let session_id = "broken-history";
    let history = registry::with_session_for_scope(&root, Some(session_id), |session| {
        Ok(session.dir.join("verify-delta-v1.json"))
    })
    .expect("open test session");
    fs::write(&history, "invalid").expect("corrupt test history");

    let (report, context) =
        delta::report_run_with_snapshot(&root.join("."), session_id, "missing", |canonical| {
            assert_eq!(canonical, root);
            (delta::scan_workspace_files(canonical), "diagnostics")
        });
    assert!(report.is_err());
    assert_eq!(context, "diagnostics");
    assert_eq!(
        fs::read_to_string(history).expect("read history"),
        "invalid"
    );
}

#[tokio::test]
async fn verify_delta_binds_to_checkpoint_command_workspace_session_and_source() {
    use agyrs_verify::delta::Observation;
    let dir = TestDir::new("delta-scope");
    let other = TestDir::new("delta-scope-other");
    let root = dir.path();
    fs::write(root.join("file.rs"), "fn before() {}").expect("seed");
    let start = || delta::Recording::begin(root, Some("scope"), "test", "bash", root);
    let report = || delta::report(root, Some("scope"), None, None);
    let observe = |errors: &[&str], status, tests| Observation {
        fingerprints: errors
            .iter()
            .map(|error| agyrs_core::rev::sha256_hex(error.as_bytes()))
            .collect(),
        status,
        tests,
        test_count: None,
        outcomes: Default::default(),
        error_labels: Vec::new(),
    };
    assert_eq!(report().await.expect("empty").state, "no_baseline");
    start()
        .await
        .expect("start")
        .finish(observe(&["old", "same"], "failed", "ran"))
        .await
        .expect("base");
    let first = report().await.expect("first");
    assert_eq!(first.state, "first_run");
    assert!(first.summary.is_none());
    checkpoint(
        root,
        json!({"action":"mark","label":"start","session_id":"scope"}),
    )
    .await;
    fs::write(root.join("file.rs"), "fn before() { external(); }").expect("external");
    start()
        .await
        .expect("start")
        .finish(observe(&["intervening"], "failed", "ran"))
        .await
        .expect("intervening");
    let out = crate::run_apply_edits(json!({"session_id":"scope","edits":[{"path":"file.rs","target":"before","replacement":"after"}]}), root, cfg()).await;
    assert!(!out.is_error, "{}", out.text);
    start()
        .await
        .expect("start")
        .finish(observe(&["new", "same"], "failed", "ran"))
        .await
        .expect("next");
    let expected = delta::Summary {
        verify: "failed".into(),
        new: 1,
        resolved: 1,
        existing: 1,
        tests: "ran".into(),
        complete: true,
    };
    let matched = delta::verified_summary(root, "scope", "start").await;
    assert_eq!(matched, Some(expected));
    assert!(
        delta::verified_summary(root, "scope", "t000")
            .await
            .is_none()
    );
    assert_eq!(
        delta::report(root, Some("scope"), None, first.current)
            .await
            .expect("pinned")
            .summary,
        matched
    );
    assert!(
        delta::verified_summary(other.path(), "scope", "start")
            .await
            .is_none()
    );
    assert!(
        delta::verified_summary(root, "other", "start")
            .await
            .is_none()
    );
    assert!(
        delta::verified_summary(root, "scope", "unknown")
            .await
            .is_none()
    );
    fs::write(root.join("file.rs"), "fn external() {}").expect("external edit");
    assert_eq!(report().await.expect("drift").state, "stale");
    assert!(
        delta::verified_summary(root, "scope", "start")
            .await
            .is_none()
    );
    for status in ["truncated", "timeout", "run_failed", "incomplete"] {
        start()
            .await
            .expect("start")
            .finish(observe(&[], status, "unknown"))
            .await
            .expect("partial");
        let partial = report().await.expect("partial");
        assert_eq!(partial.state, status);
        assert!(partial.summary.is_none());
    }
    start()
        .await
        .expect("start")
        .finish(observe(&[], "passed", "zero"))
        .await
        .expect("zero");
    let zero = report().await.expect("zero");
    assert_eq!(zero.state, "0-test");
    assert!(zero.summary.is_none());
    start()
        .await
        .expect("start")
        .finish(observe(&[], "passed", "ran"))
        .await
        .expect("passed");
    assert_eq!(
        report()
            .await
            .expect("latest")
            .summary
            .expect("baseline survived incomplete runs")
            .resolved,
        2
    );
    delta::Recording::begin(root, Some("scope"), "other", "bash", root)
        .await
        .expect("start")
        .finish(observe(&[], "passed", "unknown"))
        .await
        .expect("other");
    assert_eq!(report().await.expect("other").state, "no_baseline");
}

#[tokio::test]
async fn rollback_plan_rev_binds_head_selected_paths_force_and_disk_bytes() {
    let dir = TestDir::new("checkpoint-preview");
    let root = dir.path();
    let a = root.join("a.txt");
    apply(
        root,
        json!([{"path":"a.txt","create":"A"},{"path":"b.txt","create":"B"}]),
    )
    .await;
    let args = json!({"action":"rollback","target":"initial","paths":["a.txt"],"force":true});
    let mut preview = args.clone();
    preview["dry_run"] = json!(true);
    let out = run_checkpoint(preview.clone(), root, cfg()).await;
    let rev = out.structured_content.unwrap()["plan_rev"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(out.text.contains(&rev));
    let mut commit = args.clone();
    commit["plan_rev"] = json!(rev);
    for (key, value) in [
        ("paths", json!(["b.txt"])),
        ("force", json!(false)),
        ("target", json!("last")),
    ] {
        let mut changed = commit.clone();
        changed[key] = value;
        let out = run_checkpoint(changed, root, cfg()).await;
        assert!(
            out.is_error && out.text.contains("plan_rev"),
            "{}",
            out.text
        );
    }
    fs::write(&a, b"manual").unwrap();
    let out = run_checkpoint(commit.clone(), root, cfg()).await;
    assert!(
        out.is_error && out.text.contains("plan_rev"),
        "{}",
        out.text
    );
    assert_eq!(fs::read(&a).unwrap(), b"manual");
    fs::write(&a, b"A").unwrap();
    apply(root, json!([{"path":"c.txt","create":"C"}])).await;
    let out = run_checkpoint(commit.clone(), root, cfg()).await;
    assert!(
        out.is_error && out.text.contains("plan_rev"),
        "{}",
        out.text
    );
    let out = run_checkpoint(preview, root, cfg()).await;
    commit["plan_rev"] = out.structured_content.unwrap()["plan_rev"].clone();
    checkpoint(root, commit).await;
    assert!(!a.exists());
    assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"B");
    assert_eq!(fs::read(root.join("c.txt")).unwrap(), b"C");
}

#[tokio::test]
async fn force_preview_diffs_current_disk_to_target_and_rejects_later_drift() {
    let dir = TestDir::new("force-preview-diff");
    let root = dir.path();
    let file = root.join("note.txt");
    fs::write(&file, "original\n").unwrap();
    apply(
        root,
        json!([{"path":"note.txt","target":"original","replacement":"journaled"}]),
    )
    .await;
    fs::write(&file, "manual\n").unwrap();
    let mut args = json!({"action":"rollback","target":"initial","dry_run":true,"force":true});
    let out = run_checkpoint(args.clone(), root, cfg()).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("-manual\n"), "{}", out.text);
    assert!(out.text.contains("+original"), "{}", out.text);
    assert!(!out.text.contains("journaled"), "{}", out.text);
    assert_eq!(fs::read_to_string(&file).unwrap(), "manual\n");
    args["plan_rev"] = out.structured_content.unwrap()["plan_rev"].clone();
    args["dry_run"] = json!(false);
    fs::write(&file, "second save\n").unwrap();
    let stale = run_checkpoint(args, root, cfg()).await;
    assert!(
        stale.is_error && stale.text.contains("plan_rev"),
        "{}",
        stale.text
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "second save\n");
}

#[tokio::test]
async fn force_preview_reserves_space_for_diffs_and_binds_omitted_paths() {
    let dir = TestDir::new("force-preview-budget");
    let root = dir.path();
    let paths: Vec<_> = (0..20)
        .map(|i| format!("{i:02}-long-file-name-for-the-bounded-restore-preview.txt"))
        .collect();
    let mut edits = Vec::new();
    for path in &paths {
        fs::write(root.join(path), "original\n").unwrap();
        edits.push(json!({"path":path,"target":"original","replacement":"journaled"}));
    }
    apply(root, Value::Array(edits)).await;
    let first = root.join(&paths[0]);
    let last = paths.last().unwrap();
    fs::write(&first, "manual\n").unwrap();
    let mut args = json!({"action":"rollback","target":"initial","dry_run":true,"force":true});
    let config = ToolRuntimeConfig {
        inline_max_bytes: 1024,
        ..cfg()
    };
    let out = run_checkpoint(args.clone(), root, config).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.len() <= 1024);
    assert!(out.text.contains("-manual\n"), "{}", out.text);
    assert!(out.text.contains("+original"), "{}", out.text);
    assert!(!out.text.contains(last), "{}", out.text);
    assert_eq!(fs::read(&first).unwrap(), b"manual\n");
    let rev = out.structured_content.unwrap()["plan_rev"].clone();
    assert!(out.text.contains(rev.as_str().unwrap()), "{}", out.text);

    fs::write(root.join(last), "later\n").unwrap();
    args["plan_rev"] = rev;
    args["dry_run"] = json!(false);
    let stale = run_checkpoint(args, root, cfg()).await;
    assert!(
        stale.is_error && stale.text.contains(restore::STALE_PLAN),
        "{}",
        stale.text
    );
    assert_eq!(fs::read(&first).unwrap(), b"manual\n");
    assert_eq!(fs::read(root.join(last)).unwrap(), b"later\n");
}

#[tokio::test]
async fn forced_restore_preview_shows_added_and_removed_entries() {
    let dir = TestDir::new("force-entry-diffs");
    let root = dir.path();
    let deleted = root.join("deleted.txt");
    let created = root.join("created.txt");
    let deleted_empty = root.join("deleted-empty.txt");
    let created_empty = root.join("created-empty.txt");
    fs::write(&deleted, "before deletion\n").unwrap();
    fs::write(&deleted_empty, b"").unwrap();
    apply(
        root,
        json!([
            {"path":"deleted.txt", "delete":true},
            {"path":"created.txt", "create":"new entry\n"},
            {"path":"deleted-empty.txt", "delete":true},
            {"path":"created-empty.txt", "create":""}
        ]),
    )
    .await;
    let preview = run_checkpoint(
        json!({"action":"rollback", "target":"initial",
        "dry_run":true, "force":true}),
        root,
        cfg(),
    )
    .await;
    assert!(!preview.is_error, "{}", preview.text);
    assert!(
        preview.text.contains("+before deletion"),
        "{}",
        preview.text
    );
    assert!(preview.text.contains("-new entry"), "{}", preview.text);
    for direction in [
        "deleted-empty.txt: absent -> empty file",
        "created-empty.txt: empty file -> absent",
    ] {
        assert!(preview.text.contains(direction), "{}", preview.text);
    }
    assert!(
        !deleted.exists() && created.exists() && !deleted_empty.exists() && created_empty.is_file(),
        "preview modified disk"
    );
    let rev = preview.structured_content.unwrap()["plan_rev"].clone();
    checkpoint(
        root,
        json!({"action":"rollback","target":"initial","force":true,"plan_rev":rev}),
    )
    .await;
    assert_eq!(fs::read(deleted_empty).unwrap(), b"");
    assert!(!created_empty.exists());
}

#[tokio::test]
async fn checkpoint_rollback_guards_entire_batch_and_preserves_bytes() {
    let dir = TestDir::new("checkpoint-conflict");
    let root = dir.path();
    fs::write(root.join("a"), b"\xef\xbb\xbfalpha\r\n").expect("seed");
    checkpoint(root, json!({"action":"mark","label":"start"})).await;
    apply(
        root,
        json!([{"path":"a","target":"alpha","replacement":"beta"},{"path":"b","create":"child"}]),
    )
    .await;
    let diff = checkpoint(root, json!({"action":"diff","target":"start"})).await;
    assert!(
        diff.contains("alpha") && diff.contains("beta") && diff.contains("child"),
        "{diff}"
    );
    // Simulate the user saving unchanged decoded text with different raw bytes.
    fs::write(root.join("a"), b"beta\n").expect("manual");
    let args = json!({"action":"rollback","target":"start"});
    let err = run_checkpoint(args, root, cfg()).await;
    assert!(
        err.is_error && err.text.contains("conflict"),
        "{}",
        err.text
    );
    assert_eq!(fs::read(root.join("b")).expect("intact"), b"child");
    checkpoint(
        root,
        json!({"action":"rollback","target":"start","paths":["b"],"dry_run":true}),
    )
    .await;
    assert!(root.join("b").exists());
    checkpoint(
        root,
        json!({"action":"rollback","target":"start","paths":["b"]}),
    )
    .await;
    assert!(!root.join("b").exists());
    checkpoint(
        root,
        json!({"action":"rollback","target":"start","paths":["a"],"force":true}),
    )
    .await;
    assert_eq!(
        fs::read(root.join("a")).expect("restored"),
        b"\xef\xbb\xbfalpha\r\n"
    );
}

#[tokio::test]
async fn renames_restore_overwritten_destinations_and_checkpoint_history() {
    let dir = TestDir::new("checkpoint-rename");
    let root = dir.path();
    fs::write(root.join("a"), "left").expect("seed a");
    fs::write(root.join("b"), "right").expect("seed b");
    checkpoint(root, json!({"action":"mark","label":"start"})).await;
    let tx = apply(root, json!([{"path":"a","rename_to":"b","overwrite":true}])).await;
    let id = tx
        .split("[tx: ")
        .nth(1)
        .expect("badge")
        .split(']')
        .next()
        .expect("id");
    apply(
        root,
        json!([{"path":"b","rename_to":"c","target":"left","replacement":"final"}]),
    )
    .await;
    checkpoint(root, json!({"action":"rollback","target":id})).await;
    assert_eq!(fs::read(root.join("b")).expect("after first tx"), b"left");
    assert!(!root.join("a").exists() && !root.join("c").exists());
    checkpoint(root, json!({"action":"rollback","target":"start"})).await;
    assert_eq!(fs::read(root.join("a")).expect("original a"), b"left");
    assert_eq!(fs::read(root.join("b")).expect("original b"), b"right");
}

#[tokio::test]
async fn checkpoint_diff_omits_reverted_renames_but_keeps_live_changes() {
    let dir = TestDir::new("checkpoint-net-renames");
    let root = dir.path();
    fs::write(root.join("source.txt"), "original").unwrap();
    checkpoint(root, json!({"action":"mark","label":"base"})).await;
    apply(
        root,
        json!([
            {"path":"source.txt","rename_to":"moved.txt"},
            {"path":"kept.txt","create":"keep this"}
        ]),
    )
    .await;
    let diff = json!({"action":"diff","target":"base"});
    let moved = checkpoint(root, diff.clone()).await;
    assert!(
        moved.contains("source.txt -> ") && moved.contains("moved.txt"),
        "{moved}"
    );
    checkpoint(
        root,
        json!({"action":"rollback","target":"base","paths":["source.txt","moved.txt"]}),
    )
    .await;
    assert_eq!(fs::read(root.join("source.txt")).unwrap(), b"original");
    assert!(!root.join("moved.txt").exists());
    let restored = checkpoint(root, diff.clone()).await;
    assert!(restored.contains("kept.txt"), "{restored}");
    assert!(
        !restored.contains("source.txt") && !restored.contains("moved.txt"),
        "{restored}"
    );

    // Reusing both names for independent writes must not revive the old edge.
    apply(
        root,
        json!([
            {"path":"source.txt","target":"original","replacement":"new text"},
            {"path":"moved.txt","create":"unrelated"}
        ]),
    )
    .await;
    let reused = checkpoint(root, diff).await;
    assert!(!reused.contains("source.txt -> "), "{reused}");

    // A real swap in one transaction still has two simultaneous rename edges.
    apply(
        root,
        json!([
            {"path":"source.txt","rename_to":"moved.txt"},
            {"path":"moved.txt","rename_to":"source.txt"}
        ]),
    )
    .await;
    let swap = checkpoint(root, json!({"action":"diff","target":"last"})).await;
    assert!(
        swap.contains("source.txt -> ") && swap.contains("moved.txt -> "),
        "{swap}"
    );
}

#[tokio::test]
async fn fifth_mark_evicts_inventory_but_retains_the_rollback_anchor() {
    let dir = TestDir::new("mark-proof-eviction");
    for n in 1..=5 {
        let out = run_checkpoint_with_evidence(
            json!({"action":"mark","label":format!("task{n}")}),
            dir.path(),
            cfg(),
            &[],
            None,
            Some(|_| b"proof".to_vec()),
        )
        .await;
        assert!(
            !out.is_error && out.text.contains("inventory=stored"),
            "{}",
            out.text
        );
        assert!(out.text.contains("verify_baseline=unavailable"));
        if n == 5 {
            assert!(
                out.text.contains("evicted inventory for task1"),
                "{}",
                out.text
            );
        }
    }
    let listing = checkpoint(dir.path(), json!({"action":"list"})).await;
    assert!(
        listing.contains("task1 -> t000 [rollback=retained, inventory=unavailable]"),
        "{listing}"
    );
    assert!(listing.contains("task5 -> t000 [rollback=retained, inventory=stored]"));
    apply(dir.path(), json!([{"path":"after.txt", "create":"hello"}])).await;
    assert!(dir.path().join("after.txt").exists());
    checkpoint(dir.path(), json!({"action":"rollback", "target":"task1"})).await;
    assert!(!dir.path().join("after.txt").exists());
}

#[tokio::test]
async fn checkpoint_evidence_is_scope_bound_read_only_and_records_rename_and_rollback() {
    let read_checkpoint_evidence = |cwd: &Path, session: Option<&str>, target: &str| {
        super::read_checkpoint_evidence(cwd, session, target, false, |_| ()).map(|result| result.0)
    };
    let dir = TestDir::new("changes-scope");
    let other = TestDir::new("changes-other");
    let root = dir.path();
    fs::write(root.join("a"), "before").expect("seed");
    let out = run_checkpoint_with_evidence(
        json!({"action":"mark", "label":"task", "session_id":"first"}),
        root,
        cfg(),
        &[],
        None,
        Some(|_| b"proof".to_vec()),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let apply = crate::run_apply_edits(
        json!({"session_id":"first", "edits":[{"path":"a","rename_to":"b"}]}),
        root,
        cfg(),
    )
    .await;
    assert!(!apply.is_error, "{}", apply.text);
    let evidence = read_checkpoint_evidence(root, Some("first"), "task").expect("read");
    assert_eq!(evidence.baseline.as_deref(), Some(&b"proof"[..]));
    assert_eq!(evidence.events.len(), 2);
    assert!(
        evidence
            .events
            .iter()
            .any(|item| item.path == "a" && item.after.is_none())
    );
    assert!(
        evidence
            .events
            .iter()
            .any(|item| item.path == "b" && item.renamed_from.as_deref() == Some("a"))
    );
    assert!(read_checkpoint_evidence(other.path(), Some("first"), "task").is_err());
    assert!(read_checkpoint_evidence(root, Some("second"), "task").is_err());
    checkpoint(
        root,
        json!({"action":"rollback", "target":"task", "session_id":"first"}),
    )
    .await;
    let evidence = read_checkpoint_evidence(root, Some("first"), "task").expect("rolled back");
    assert!(
        evidence
            .events
            .iter()
            .any(|item| item.source == JournalSource::Rollback)
    );
    let (_, canonical) = crate::commit::fs_ops::anchor_workspace_boundary(root);
    if let Some(private) = agyrs_core::paths::resolve_plugin_data_dir() {
        let scope = resolve_scope(&canonical, Some("first"));
        let store = private
            .join("checkpoints")
            .join(scope.workspace_key)
            .join(scope.session_key);
        let meta = store.join("meta.json");
        let original = fs::read(&meta).expect("stored metadata");
        evict_scope_from_registry(&canonical, Some("first"));
        let evidence = read_checkpoint_evidence(root, Some("first"), "task").expect("cold read");
        assert_eq!(evidence.baseline.as_deref(), Some(&b"proof"[..]));
        assert_eq!(fs::read(&meta).expect("unchanged metadata"), original);
        let (changed, ()) =
            super::read_checkpoint_evidence(root, Some("first"), "task", false, |_| {
                let mut concurrent = original.clone();
                concurrent.push(b' ');
                fs::write(&meta, concurrent).expect("simulate concurrent metadata change");
            })
            .expect("overlapping read");
        assert!(changed.partial);
        let first = store.join("t001.json");
        let hidden = store.join("missing");
        fs::rename(&first, &hidden).expect("simulate missing transaction");
        let missing =
            read_checkpoint_evidence(root, Some("first"), "task").expect("partial evidence");
        assert!(missing.partial);
        fs::rename(&hidden, &first).expect("restore transaction fixture");
        let mut data: Value = serde_json::from_slice(&original).expect("metadata");
        data["updated_at_ms"] = 1.into();
        let expired = data.to_string();
        fs::write(&meta, &expired).expect("expire");
        assert!(read_checkpoint_evidence(root, Some("first"), "task").is_err());
        assert_eq!(fs::read_to_string(&meta).expect("not renewed"), expired);
        assert!(store.join("t001.json").is_file());
    }
}

#[test]
fn blobs_deduplicate_and_oldest_eviction_invalidates_old_marks() {
    let dir = TestDir::new("checkpoint-storage");
    let root = dir.path().join("workspace");
    let mut session = Session::open_in(&dir.path().join("private/tx"), 5000).expect("open");
    let stored = session.dir.clone();
    let mut p = PlannedWrite::new_write(root.join("a"), "a".into(), false);
    p.new_bytes = vec![7; 3000];
    let mut q = p.clone();
    q.write_target_path = root.join("b");
    session
        .record(&root, &[p.clone(), q], &[], &[])
        .expect("dedup");
    assert_eq!(session.blobs.len(), 1);
    assert!(session.check_workspace(&root).is_ok());
    assert!(session.check_workspace(dir.path()).is_err());
    let mut duplicated = session.records[0].changes.clone();
    for change in &mut duplicated {
        change.before = change.after.clone();
    }
    assert!(super::restore::preflight_restore_size(&session, &duplicated, 5000).is_err());
    session.labels.insert((root.clone(), "start".into()), 0);
    p.new_bytes = vec![8; 3000];
    session.record(&root, &[p], &[], &[]).expect("evict");
    assert_eq!(session.records.len(), 1);
    assert!(session.resolve(&root, "start").is_err());
    assert!(session.bytes <= session.limit);
    assert_eq!(fs::read_dir(&stored).expect("blobs").count(), 3);
    drop(session);
    assert!(!stored.exists());
}

#[tokio::test]
async fn rollback_restores_file_directory_transitions_without_touching_foreign_children() {
    let root = TestDir::new("journal-directories");
    let root = root.path();
    fs::write(root.join("config"), "old").expect("seed file");
    checkpoint(root, json!({"action":"mark","label":"start"})).await;
    apply(
        root,
        json!([
            {"path":"config","delete":true},{"path":"config/sub/file","create":"agent"},
            {"path":"other","create":"second file"}
        ]),
    )
    .await;
    checkpoint(root, json!({"action":"mark","label":"directory"})).await;
    fs::write(root.join("config/sub/manual"), "manual").expect("external write");
    let args = json!({"action":"rollback","target":"start","force":true});
    let out = run_checkpoint(args.clone(), root, cfg()).await;
    assert!(out.is_error && out.text.contains("manual"), "{}", out.text);
    assert_eq!(
        fs::read(root.join("config/sub/file")).expect("unchanged"),
        b"agent"
    );
    assert!(root.join("other").exists());
    fs::remove_file(root.join("config/sub/manual")).expect("remove foreign file");
    checkpoint(root, args).await;
    assert_eq!(fs::read(root.join("config")).expect("restored"), b"old");
    assert!(!root.join("other").exists());
    checkpoint(root, json!({"action":"rollback","target":"directory"})).await;
    assert_eq!(
        fs::read(root.join("config/sub/file")).expect("redo directory"),
        b"agent"
    );
}

#[test]
fn locked_discarded_transaction_keeps_checkpoint_history_on_reload() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = TestDir::new("checkpoint-locked-index");
    let root = dir.path().join("workspace");
    let store = dir.path().join("checkpoints/ws/tx");
    let mut session = Session::open_persistent_in(&store, &root, 64 * 1024).expect("open");
    let mut plan = PlannedWrite::new_write(root.join("a"), "a".into(), false);
    for i in 1..=5 {
        plan.new_bytes = vec![i; 128];
        session
            .record(&root, &[plan.clone()], &[], &[])
            .expect("record");
    }
    session.labels.insert((root.clone(), "earlier".into()), 4);
    let index = store.join("t005.json");
    let locked = fs::OpenOptions::new()
        .read(true)
        .share_mode(3) // allow reads and writes, deny deletion
        .open(&index)
        .expect("lock index");
    session.remove_record(5);
    let unique_hash = digest(&[5; 128]).expect("hash");
    assert!(
        store.join(&unique_hash).is_file(),
        "live index lost its blob"
    );
    drop(session);
    let mut reopened = Session::open_persistent_in(&store, &root, 64 * 1024).expect("reopen");
    assert_eq!(reopened.floor, 0);
    assert_eq!(reopened.resolve(&root, "earlier"), Ok(4));
    assert_eq!(
        reopened.records.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    // A second process can still checkpoint identical content while the retired index
    // is locked. After cleanup the shared blob belongs to t006.
    plan.new_bytes = vec![5; 128];
    assert_eq!(
        reopened
            .record(&root, &[plan], &[], &[])
            .expect("reuse retired blob"),
        6
    );
    drop(locked);
    reopened.reload_from_disk_locked().expect("retry cleanup");
    assert!(!index.exists());
    assert_eq!(reopened.floor, 0);
    assert_eq!(reopened.resolve(&root, "earlier"), Ok(4));
    assert!(store.join(&unique_hash).exists());
    reopened.remove_record(6);
    assert!(!store.join(unique_hash).exists());
}
#[test]
fn failed_blob_cleanup_releases_all_references_and_retries() {
    let dir = TestDir::new("checkpoint-locked-blob");
    let root = dir.path().join("workspace");
    let mut session = Session::open_in(&dir.path().join("private/tx"), 5000).expect("open");
    let mut a = PlannedWrite::new_write(root.join("a"), "a".into(), false);
    let mut b = PlannedWrite::new_write(root.join("b"), "b".into(), false);
    a.new_bytes = vec![1; 128];
    b.new_bytes = vec![2; 128];
    let id = session
        .record(&root, &[a.clone(), b.clone()], &[], &[])
        .expect("write");
    let first_hash = session.records[0]
        .blob_hashes()
        .into_iter()
        .next()
        .expect("blob")
        .to_owned();
    let blocked = session.dir.join(first_hash);
    // remove_file fails on a directory on both Windows and Unix.
    fs::remove_file(&blocked).expect("unlink");
    fs::create_dir(&blocked).expect("block cleanup");
    session.remove_record(id);
    assert!(session.records.is_empty() && session.blobs.is_empty());
    assert_eq!(session.bytes, 128, "charge pending deletion to disk quota");
    fs::remove_dir(&blocked).expect("allow cleanup");
    let id = session
        .record(&root, &[a, b], &[], &[])
        .expect("write again");
    session.remove_record(id);
    assert!(session.blobs.is_empty());
    assert_eq!(session.bytes, 0);
}

#[tokio::test]
async fn directory_only_rollback_lists_and_counts_removed_and_recreated_directories() {
    let dir = TestDir::new("checkpoint-directories-only");
    let root = dir.path();
    let parent = root.join("nested");
    checkpoint(root, json!({"action":"mark","label":"before"})).await;
    apply(root, json!([{"path":"nested/file","create":"new"}])).await;
    checkpoint(
        root,
        json!({"action":"rollback","target":"before","paths":["nested/file"]}),
    )
    .await;
    checkpoint(root, json!({"action":"mark","label":"empty-dir"})).await;
    for (target, should_exist) in [("before", false), ("empty-dir", true)] {
        let dry = checkpoint(
            root,
            json!({"action":"rollback","target":target,"dry_run":true}),
        )
        .await;
        assert!(
            dry.contains("Would restore 1 path(s)") && dry.contains("nested"),
            "{dry}"
        );
        assert_ne!(parent.is_dir(), should_exist);
        let actual = checkpoint(root, json!({"action":"rollback","target":target})).await;
        assert!(
            actual.contains("Restored 1 path(s)") && actual.contains("nested"),
            "{actual}"
        );
        assert_eq!(parent.is_dir(), should_exist);
    }
    let noop_dry = checkpoint(
        root,
        json!({"action":"rollback","target":"empty-dir","dry_run":true}),
    )
    .await;
    let receipt = registry::scope_receipt(&canonicalize_best_effort(root), "default");
    assert_eq!(noop_dry, format!("No changes to restore.\n{receipt}"));
}

#[test]
fn check_workspace_rejects_aliased_workspace_root_containing_journal() {
    use crate::commit::fs_ops::{create_dir_alias, remove_dir_alias};

    let dir = TestDir::new("checkpoint-aliased-root");
    let real_root = dir.path().join("real_root");
    let outside_real = dir.path().join("outside_real");
    let alias_root = dir.path().join("alias_root");
    let outside_alias = dir.path().join("outside_alias");
    fs::create_dir_all(&real_root).expect("mkdir real_root");
    fs::create_dir_all(&outside_real).expect("mkdir outside_real");
    create_dir_alias(&real_root, &alias_root);
    create_dir_alias(&outside_real, &outside_alias);

    let session1 = Session::open_in(&real_root.join("private/tx"), 5000).expect("open session1");
    assert!(session1.check_workspace(&alias_root).is_err());
    assert!(session1.check_workspace(&outside_alias).is_ok());
    drop(session1);

    let session2 = Session::open_in(&alias_root.join("private/tx2"), 5000).expect("open session2");
    assert!(session2.check_workspace(&real_root).is_err());
    drop(session2);

    remove_dir_alias(&alias_root);
    remove_dir_alias(&outside_alias);
}

#[tokio::test]
async fn checkpoint_rollback_respects_outside_cwd_opt_in_while_preserving_readonly_guards() {
    // The process-wide read-only policy is part of every concurrent edit's plan_id.
    if !isolated_plugin_data::in_child() {
        return;
    }
    struct ResetReadOnlyDirs;
    impl Drop for ResetReadOnlyDirs {
        fn drop(&mut self) {
            crate::set_process_read_only_dirs(Vec::new());
        }
    }

    let dir = TestDir::new("checkpoint-outside-cwd-ro");
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    let outside_ro = dir.path().join("outside_ro");
    let ws_git = ws.join(".git");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&outside).expect("mkdir outside");
    fs::create_dir_all(&outside_ro).expect("mkdir outside_ro");
    fs::create_dir_all(&ws_git).expect("mkdir .git");

    let in_file = ws.join("in.txt");
    let ext_file = outside.join("ext.txt");
    let guarded_file = outside_ro.join("guarded.txt");
    fs::write(&in_file, "in-v1\n").expect("seed in");
    fs::write(&ext_file, "ext-v1\n").expect("seed ext");
    fs::write(&guarded_file, "guard-v1\n").expect("seed guarded");

    let mark = run_checkpoint_with_outside_cwd(
        json!({"action": "mark", "label": "start"}),
        &ws,
        cfg(),
        false,
    )
    .await;
    assert!(!mark.is_error, "{}", mark.text);

    let applied = crate::run_apply_edits_with_outside_cwd(
        json!({
            "edits": [
                {"path": "in.txt", "hunks": [{"target": "in-v1", "replacement": "in-v2"}]},
                {"path": "../outside/ext.txt", "hunks": [{"target": "ext-v1", "replacement": "ext-v2"}]},
                {"path": "../outside_ro/guarded.txt", "hunks": [{"target": "guard-v1", "replacement": "guard-v2"}]}
            ]
        }),
        &ws,
        cfg(),
        true,
    )
    .await;
    assert!(!applied.is_error, "{}", applied.text);

    // 1. With allow_outside_cwd = false, rollback touching outside-cwd paths must fail closed.
    let dry_denied = run_checkpoint_with_outside_cwd(
        json!({"action": "rollback", "target": "start", "dry_run": true, "paths": ["../outside/ext.txt"]}),
        &ws,
        cfg(),
        false,
    )
    .await;
    assert!(
        dry_denied.is_error && dry_denied.text.contains("outside workspace"),
        "{}",
        dry_denied.text
    );

    let rb_denied = run_checkpoint_with_outside_cwd(
        json!({"action": "rollback", "target": "start"}),
        &ws,
        cfg(),
        false,
    )
    .await;
    assert!(rb_denied.is_error, "{}", rb_denied.text);
    assert_eq!(fs::read_to_string(&in_file).expect("in"), "in-v2\n");
    assert_eq!(fs::read_to_string(&ext_file).expect("ext"), "ext-v2\n");

    let rb_path_denied = run_checkpoint_with_outside_cwd(
        json!({"action": "rollback", "target": "start", "paths": ["../outside/ext.txt"]}),
        &ws,
        cfg(),
        false,
    )
    .await;
    assert!(
        rb_path_denied.is_error && rb_path_denied.text.contains("outside workspace"),
        "{}",
        rb_path_denied.text
    );
    assert_eq!(fs::read_to_string(&ext_file).expect("ext"), "ext-v2\n");

    // 2. With allow_outside_cwd = true, read_only_dirs remains strictly blocked.
    {
        crate::set_process_read_only_dirs(vec![outside_ro.clone()]);
        let _ro_guard = ResetReadOnlyDirs;

        let ro_blocked = run_checkpoint_with_outside_cwd(
            json!({"action": "rollback", "target": "start"}),
            &ws,
            cfg(),
            true,
        )
        .await;
        assert!(
            ro_blocked.is_error && ro_blocked.text.contains("read-only directory"),
            "{}",
            ro_blocked.text
        );
        assert_eq!(
            fs::read_to_string(&guarded_file).expect("guarded"),
            "guard-v2\n"
        );
        assert_eq!(fs::read_to_string(&ext_file).expect("ext"), "ext-v2\n");
        assert_eq!(fs::read_to_string(&in_file).expect("in"), "in-v2\n");

        let ro_path_blocked = run_checkpoint_with_outside_cwd(
            json!({"action": "rollback", "target": "start", "paths": ["../outside_ro/guarded.txt"]}),
            &ws,
            cfg(),
            true,
        )
        .await;
        assert!(
            ro_path_blocked.is_error && ro_path_blocked.text.contains("read-only directory"),
            "{}",
            ro_path_blocked.text
        );

        // 3. Opt-in allow_outside_cwd = true allows dry_run & selective rollback on non-read-only external files.
        let dry_ok = run_checkpoint_with_outside_cwd(
            json!({"action": "rollback", "target": "start", "dry_run": true, "paths": ["../outside/ext.txt"]}),
            &ws,
            cfg(),
            true,
        )
        .await;
        assert!(
            !dry_ok.is_error
                && dry_ok.text.contains("Would restore")
                && dry_ok.text.contains("ext.txt"),
            "{}",
            dry_ok.text
        );

        let rb_ok = run_checkpoint_with_outside_cwd(
            json!({"action": "rollback", "target": "start", "paths": ["in.txt", "../outside/ext.txt"]}),
            &ws,
            cfg(),
            true,
        )
        .await;
        assert!(!rb_ok.is_error, "{}", rb_ok.text);
        assert_eq!(fs::read_to_string(&in_file).expect("in"), "in-v1\n");
        assert_eq!(fs::read_to_string(&ext_file).expect("ext"), "ext-v1\n");
        assert_eq!(
            fs::read_to_string(&guarded_file).expect("guarded still protected"),
            "guard-v2\n"
        );
    }

    // 4. .git paths remain strictly blocked even when allow_outside_cwd = true.
    let git_head = ws_git.join("HEAD");
    fs::write(&git_head, "corrupted\n").expect("seed HEAD");
    let mut local_session =
        Session::open_in(&dir.path().join("private/tx"), 64 * 1024).expect("open session");
    let mut git_change = Change::new(
        &git_head,
        Image::File(digest(b"ref: refs/heads/main\n").expect("hash")),
    );
    git_change.after = Image::File(digest(b"corrupted\n").expect("hash"));
    let (_, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let git_err = restore::rollback(
        &mut local_session,
        restore::RestoreScope {
            norm_root: &ws,
            canon_root: &canon_ws,
            allow_outside_cwd: true,
            extra_writable_dirs: &[],
        },
        &[git_change],
        restore::RollbackOptions {
            force: true,
            ..Default::default()
        },
        cfg(),
        &LockConflicts::default(),
    )
    .expect_err(".git rollback must stay blocked even when allow_outside_cwd is true");
    assert!(
        git_err.contains("Git internal metadata") || git_err.contains(".git"),
        "unexpected git error: {git_err}"
    );
    assert_eq!(
        fs::read_to_string(&git_head).expect("HEAD untouched"),
        "corrupted\n"
    );
}

#[tokio::test]
async fn aliased_workspace_accepts_canonical_paths_verify_cwd_and_checkpoint_paths() {
    use crate::commit::fs_ops::{create_dir_alias, remove_dir_alias};

    struct AliasGuard(Vec<PathBuf>);
    impl Drop for AliasGuard {
        fn drop(&mut self) {
            for p in self.0.iter().rev() {
                remove_dir_alias(p);
            }
        }
    }

    let dir = TestDir::new("aliased-ws-canon");
    let real_ws = dir.path().join("real_ws");
    let real_sub = real_ws.join("sub");
    let outside = dir.path().join("outside");
    let alias_ws = dir.path().join("alias_ws");
    let escape_dir = real_ws.join("escape_dir");
    fs::create_dir_all(&real_sub).expect("mkdir real_sub");
    fs::create_dir_all(&outside).expect("mkdir outside");
    create_dir_alias(&real_ws, &alias_ws);
    create_dir_alias(&outside, &escape_dir);
    let _aliases = AliasGuard(vec![alias_ws.clone(), escape_dir.clone()]);

    let file_a = real_ws.join("a.txt");
    let file_b = real_sub.join("b.txt");
    let file_c = real_sub.join("c.txt");
    let secret = outside.join("secret.txt");
    fs::write(&file_a, "a = 1\n").expect("seed a");
    fs::write(&file_b, "b = 1\n").expect("seed b");
    fs::write(&file_c, "c = 1\n").expect("seed c");
    fs::write(&secret, "s = 1\n").expect("seed secret");

    let mark = run_checkpoint_with_outside_cwd(
        json!({"action": "mark", "label": "base"}),
        &alias_ws,
        cfg(),
        false,
    )
    .await;
    assert!(!mark.is_error, "{}", mark.text);

    // 1. Canonical path, alias path, relative path, and canonical verify.cwd all succeed under aliased cwd.
    let edit_out = crate::run_apply_edits_with_outside_cwd(
        json!({
            "edits": [
                {"path": file_a.to_string_lossy(), "hunks": [{"target": "a = 1", "replacement": "a = 2"}]},
                {"path": alias_ws.join("sub").join("b.txt").to_string_lossy(), "hunks": [{"target": "b = 1", "replacement": "b = 2"}]},
                {"path": "sub/c.txt", "hunks": [{"target": "c = 1", "replacement": "c = 2"}]}
            ],
            "verify": {
                "command": "echo verify-ok",
                "cwd": real_sub.to_string_lossy()
            }
        }),
        &alias_ws,
        cfg(),
        false,
    )
    .await;
    assert!(!edit_out.is_error, "{}", edit_out.text);
    assert!(edit_out.text.contains("Verify [PASS"), "{}", edit_out.text);
    assert_eq!(fs::read_to_string(&file_a).expect("a"), "a = 2\n");
    assert_eq!(fs::read_to_string(&file_b).expect("b"), "b = 2\n");
    assert_eq!(fs::read_to_string(&file_c).expect("c"), "c = 2\n");

    // 2. Directory-alias escapes inside the aliased workspace remain strictly rejected.
    let escape_edit = crate::run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{"path": "escape_dir/secret.txt", "hunks": [{"target": "s = 1", "replacement": "s = 2"}]}]
        }),
        &alias_ws,
        cfg(),
        false,
    )
    .await;
    assert!(
        escape_edit.is_error && escape_edit.text.contains("via symlink"),
        "{}",
        escape_edit.text
    );
    assert_eq!(fs::read_to_string(&secret).expect("secret"), "s = 1\n");

    let escape_verify = crate::run_apply_edits_with_outside_cwd(
        json!({
            "edits": [{"path": "a.txt", "hunks": [{"target": "a = 2", "replacement": "a = 3"}]}],
            "verify": {"command": "echo nope", "cwd": "escape_dir"}
        }),
        &alias_ws,
        cfg(),
        false,
    )
    .await;
    assert!(
        escape_verify.is_error
            && escape_verify.text.contains("verify_cwd")
            && escape_verify.text.contains("via symlink"),
        "{}",
        escape_verify.text
    );

    let escape_ckpt = run_checkpoint_with_outside_cwd(
        json!({"action": "rollback", "target": "base", "dry_run": true, "paths": ["escape_dir/secret.txt"]}),
        &alias_ws,
        cfg(),
        false,
    )
    .await;
    assert!(
        escape_ckpt.is_error && escape_ckpt.text.contains("outside"),
        "{}",
        escape_ckpt.text
    );

    // 3. list shares canonical workspace key across alias/real roots; checkpoint paths accept all 3 spellings.
    for root in [&alias_ws, &real_ws] {
        let listed =
            run_checkpoint_with_outside_cwd(json!({"action": "list"}), root, cfg(), false).await;
        assert!(
            !listed.is_error && listed.text.contains("base ->"),
            "{}",
            listed.text
        );
    }

    let dry_canon = run_checkpoint_with_outside_cwd(
        json!({"action": "rollback", "target": "base", "dry_run": true, "paths": [file_a.to_string_lossy()]}),
        &alias_ws,
        cfg(),
        false,
    )
    .await;
    assert!(
        !dry_canon.is_error
            && dry_canon.text.contains("Would restore")
            && dry_canon.text.contains("a.txt"),
        "{}",
        dry_canon.text
    );

    let rb_canon = run_checkpoint_with_outside_cwd(
        json!({"action": "rollback", "target": "base", "paths": [file_a.to_string_lossy()]}),
        &alias_ws,
        cfg(),
        false,
    )
    .await;
    assert!(!rb_canon.is_error, "{}", rb_canon.text);
    assert_eq!(fs::read_to_string(&file_a).expect("a restored"), "a = 1\n");
    assert_eq!(fs::read_to_string(&file_b).expect("b intact"), "b = 2\n");

    let rb_alias = run_checkpoint_with_outside_cwd(
        json!({"action": "rollback", "target": "base", "paths": [alias_ws.join("sub").join("b.txt").to_string_lossy()]}),
        &alias_ws,
        cfg(),
        false,
    )
    .await;
    assert!(!rb_alias.is_error, "{}", rb_alias.text);
    assert_eq!(fs::read_to_string(&file_b).expect("b restored"), "b = 1\n");
    assert_eq!(fs::read_to_string(&file_c).expect("c intact"), "c = 2\n");

    let rb_rel = run_checkpoint_with_outside_cwd(
        json!({"action": "rollback", "target": "base", "paths": ["sub/c.txt"]}),
        &alias_ws,
        cfg(),
        false,
    )
    .await;
    assert!(!rb_rel.is_error, "{}", rb_rel.text);
    assert_eq!(fs::read_to_string(&file_c).expect("c restored"), "c = 1\n");
}

#[tokio::test]
async fn rollback_restores_file_replaced_by_different_case_directory() {
    // 1. Direct rollback regression covering `before_path != after_path` + `Image::Directory`
    //    across all platforms (avoids bogus `PlanKind::Rename` on a removed directory).
    let dir = TestDir::new("checkpoint-case-dir-file");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let (norm_ws, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let mut session = Session::open_in(&dir.path().join("private/tx"), 64 * 1024).expect("open");
    let mut seed_plan = PlannedWrite::new_write(canon_ws.join("Config"), "Config".into(), false);
    seed_plan.new_bytes = b"original\n".to_vec();
    session
        .record(&canon_ws, &[seed_plan], &[], &[])
        .expect("seed blob");
    let before_img = session.records[0].changes[0].after.clone();

    let lower_dir = canon_ws.join("config");
    fs::create_dir(&lower_dir).expect("mkdir config");
    let change = Change {
        before_path: canon_ws.join("Config"),
        after_path: lower_dir.clone(),
        before: before_img,
        after: Image::Directory,
    };
    let restored = restore::rollback(
        &mut session,
        restore::RestoreScope {
            norm_root: &norm_ws,
            canon_root: &canon_ws,
            allow_outside_cwd: false,
            extra_writable_dirs: &[],
        },
        &[change],
        restore::RollbackOptions::default(),
        cfg(),
        &LockConflicts::default(),
    )
    .expect("rollback must remove directory and write restored file");
    assert!(
        restored.contains("Restored") && restored.contains("Config"),
        "{restored}"
    );
    assert_eq!(
        fs::read(canon_ws.join("Config")).expect("restored file"),
        b"original\n"
    );
    assert_eq!(
        crate::commit::fs_ops::resolve_actual_disk_path(&lower_dir),
        Some(canon_ws.join("Config"))
    );

    // 2. End-to-end two-transaction delete `Config` -> create `config/sub/file` -> rollback.
    let e2e = dir.path().join("e2e");
    fs::create_dir_all(&e2e).expect("mkdir e2e");
    let (_, canon_e2e) = crate::commit::fs_ops::anchor_workspace_boundary(&e2e);
    fs::write(e2e.join("Config"), "e2e-orig\n").expect("seed Config");
    checkpoint(&e2e, json!({"action": "mark", "label": "start"})).await;
    apply(&e2e, json!([{"path": "Config", "delete": true}])).await;
    apply(
        &e2e,
        json!([{"path": "config/sub/file", "create": "child\n"}]),
    )
    .await;
    checkpoint(&e2e, json!({"action": "rollback", "target": "start"})).await;
    assert_eq!(
        fs::read(e2e.join("Config")).expect("e2e restored"),
        b"e2e-orig\n"
    );
    assert!(!e2e.join("config/sub/file").exists());
    assert_eq!(
        crate::commit::fs_ops::resolve_actual_disk_path(&canon_e2e.join("config")),
        Some(canon_e2e.join("Config"))
    );
}

#[tokio::test]
async fn selected_rollback_names_only_matching_transactions_in_preview_and_receipt() {
    let dir = TestDir::new("checkpoint-selected-gap");
    let root = dir.path();
    fs::write(root.join("a.txt"), "a0").unwrap();
    fs::write(root.join("b.txt"), "b0").unwrap();
    apply(
        root,
        json!([
            {"path":"a.txt","target":"a0","replacement":"a1"},
            {"path":"b.txt","target":"b0","replacement":"b1"}
        ]),
    )
    .await;
    apply(
        root,
        json!([{"path":"b.txt","target":"b1","replacement":"b2"}]),
    )
    .await;
    apply(
        root,
        json!([{"path":"a.txt","target":"a1","replacement":"a2"}]),
    )
    .await;
    let mut args = json!({"action":"rollback","target":"initial","paths":["a.txt"],"dry_run":true});
    let preview = run_checkpoint(args.clone(), root, cfg()).await;
    assert!(!preview.is_error, "{}", preview.text);
    args["dry_run"] = json!(false);
    args["plan_rev"] = preview.structured_content.unwrap()["plan_rev"].clone();
    let receipt = checkpoint(root, args).await;
    for msg in [preview.text, receipt] {
        assert!(
            msg.contains("selected paths in t001, t003 (initial baseline kept)"),
            "{msg}"
        );
        assert!(msg.contains("a.txt") && !msg.contains("b.txt"), "{msg}");
    }
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"a0");
    assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"b2");
}

#[tokio::test]
async fn checkpoint_diff_filters_by_paths_and_rejects_invalid_action_flags() {
    let dir = TestDir::new("checkpoint-diff-paths");
    let root = dir.path();
    fs::write(root.join("a.txt"), "a1\n").expect("seed a");
    fs::write(root.join("b.txt"), "b1\n").expect("seed b");
    fs::write(root.join("c.txt"), "c1\n").expect("seed c");
    checkpoint(root, json!({"action": "mark", "label": "start"})).await;
    apply(
        root,
        json!([
            {"path": "a.txt", "target": "a1", "replacement": "a2"},
            {"path": "b.txt", "target": "b1", "replacement": "b2"}
        ]),
    )
    .await;

    let filtered = checkpoint(
        root,
        json!({"action": "diff", "target": "start", "paths": ["a.txt"]}),
    )
    .await;
    assert!(
        filtered.contains("a.txt") && filtered.contains("a2") && !filtered.contains("b.txt"),
        "{filtered}"
    );

    let untouched = run_checkpoint(
        json!({"action": "diff", "target": "start", "paths": ["c.txt"]}),
        root,
        cfg(),
    )
    .await;
    assert!(
        untouched.is_error
            && untouched
                .text
                .contains("Path has no changes since this checkpoint"),
        "{}",
        untouched.text
    );

    for bad_diff in [
        json!({"action": "diff", "target": "start", "dry_run": true}),
        json!({"action": "diff", "target": "start", "force": true}),
    ] {
        let out = run_checkpoint(bad_diff, root, cfg()).await;
        assert!(
            out.is_error
                && out
                    .text
                    .contains("dry_run and force apply only to rollback"),
            "{}",
            out.text
        );
    }

    for bad_paths in [
        json!({"action": "list", "paths": ["a.txt"]}),
        json!({"action": "mark", "label": "bad", "paths": ["a.txt"]}),
    ] {
        let out = run_checkpoint(bad_paths, root, cfg()).await;
        assert!(
            out.is_error && out.text.contains("paths applies only to diff or rollback"),
            "{}",
            out.text
        );
    }
}

#[tokio::test]
async fn checkpoint_list_shows_t000_baseline_and_compact_path_summaries() {
    let dir = TestDir::new("checkpoint-list-summary");
    let root = dir.path();
    fs::create_dir_all(root.join("sub")).expect("mkdir sub");

    let initial = checkpoint(root, json!({"action": "list"})).await;
    assert!(
        initial.contains("t000") && initial.contains("session start baseline"),
        "{initial}"
    );

    apply(
        root,
        json!([
            {"path": "sub/a.txt", "create": "a\n"},
            {"path": "sub/b.txt", "create": "b\n"},
            {"path": "sub/c.txt", "create": "c\n"},
            {"path": "sub/d.txt", "create": "d\n"}
        ]),
    )
    .await;
    let listed = checkpoint(root, json!({"action": "list"})).await;
    assert!(
        listed.contains("4 path(s)  [sub/a.txt, sub/b.txt, sub/c.txt (+1 more)]"),
        "{listed}"
    );

    // Local session verifies rename path summary (`before -> after`) and hiding `t000` after expiry.
    let ws = dir.path().join("local_ws");
    let mut session = Session::open_in(&dir.path().join("private/tx"), 64 * 1024).expect("open");
    session.records.push_back(Record {
        id: 1,
        root: ws.clone(),
        time_ms: 123,
        source: JournalSource::Apply,
        renames: Vec::new(),
        hook_batch: None,
        changes: vec![Change {
            before_path: ws.join("Old.rs"),
            after_path: ws.join("old.rs"),
            before: Image::Absent,
            after: Image::Absent,
        }],
        disk_bytes: 0,
    });
    let with_baseline = session.list(&ws);
    assert!(
        with_baseline.contains("t000") && with_baseline.contains("[Old.rs -> old.rs]"),
        "{with_baseline}"
    );
    session.expire_through(1);
    let after_expiry = session.list(&ws);
    assert!(
        !after_expiry.contains("t000") && after_expiry.contains("[Old.rs -> old.rs]"),
        "{after_expiry}"
    );
}

#[tokio::test]
async fn exclusive_latest_target_returns_actionable_baseline_hint() {
    let extract_tx = |text: &str| -> String {
        text.split("[tx: ")
            .nth(1)
            .expect("tx badge")
            .split(']')
            .next()
            .expect("tx id")
            .to_owned()
    };

    let dir = TestDir::new("checkpoint-exclusive-hint");
    let root = dir.path();
    let file = root.join("a.txt");
    fs::write(&file, "v0\n").expect("seed");

    let tx1 = extract_tx(
        &apply(
            root,
            json!([{"path": "a.txt", "target": "v0", "replacement": "v1"}]),
        )
        .await,
    );
    let diff1 = checkpoint(root, json!({"action": "diff", "target": tx1})).await;
    assert!(
        diff1.contains(&format!("No changes since {tx1}."))
            && diff1.contains("exclusive baseline")
            && diff1.contains("pass target \"t000\""),
        "{diff1}"
    );
    let rb1 = checkpoint(
        root,
        json!({"action": "rollback", "target": tx1, "dry_run": true}),
    )
    .await;
    assert!(
        rb1.contains("No changes to restore.")
            && rb1.contains("exclusive baseline")
            && rb1.contains("pass target \"t000\""),
        "{rb1}"
    );

    let second = apply(
        root,
        json!([{"path":"a.txt","target":"v1","replacement":"v2"}]),
    )
    .await;
    assert!(second.contains(&format!("[prev: {tx1}]")), "{second}");
    let tx2 = extract_tx(&second);
    let diff2 = checkpoint(root, json!({"action": "diff", "target": tx2})).await;
    assert!(
        diff2.contains(&format!("No changes since {tx2}."))
            && diff2.contains(&format!("pass target \"{tx1}\"")),
        "{diff2}"
    );
    let rb2 = checkpoint(root, json!({"action": "rollback", "target": tx2})).await;
    assert!(
        rb2.contains("No changes to restore.") && rb2.contains(&format!("pass target \"{tx1}\"")),
        "{rb2}"
    );

    checkpoint(root, json!({"action": "rollback", "target": tx1})).await;
    assert_eq!(fs::read_to_string(&file).expect("after tx1"), "v1\n");
    checkpoint(root, json!({"action": "rollback", "target": "t000"})).await;
    assert_eq!(fs::read_to_string(&file).expect("after t000"), "v0\n");
}

#[tokio::test]
async fn quota_eviction_advances_floor_baseline_expiry_hint_and_rollback() {
    let dir = TestDir::new("checkpoint-floor-eviction");
    let ws = dir.path().join("workspace");
    let other_ws = dir.path().join("other_ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    fs::create_dir_all(&other_ws).expect("mkdir other_ws");
    let (norm_ws, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let (_, canon_other) = crate::commit::fs_ops::anchor_workspace_boundary(&other_ws);

    let mut session = Session::open_in(&dir.path().join("private/tx"), 10_000).expect("open");
    let record_create = |session: &mut Session, name: &str, bytes: Vec<u8>| -> u64 {
        let path = canon_ws.join(name);
        fs::write(&path, &bytes).expect("seed file");
        let mut plan = PlannedWrite::new_write(path, name.to_string(), false);
        plan.new_bytes = bytes;
        session
            .record(&canon_ws, &[plan], &[], &[])
            .expect("record tx")
    };

    let t1 = record_create(&mut session, "f1.txt", vec![b'a'; 4_000]);
    let t2 = record_create(&mut session, "f2.txt", vec![b'b'; 4_000]);
    let t3 = record_create(&mut session, "f3.txt", vec![b'c'; 4_000]);
    let t4 = record_create(&mut session, "f4.txt", "line-4\n".repeat(930).into_bytes());
    assert_eq!((t1, t2, t3, t4), (1, 2, 3, 4));
    assert_eq!(session.floor, 3);
    assert_eq!(session.records.len(), 1);
    assert_eq!(session.records[0].id, 4);

    // 1. Numeric IDs below floor report expiry instead of "Unknown transaction".
    for expired in ["t000", "t001", "t002"] {
        assert_eq!(
            session
                .resolve(&canon_ws, expired)
                .expect_err("expected expired"),
            "Checkpoint has expired",
            "target={expired}"
        );
    }

    // 2. Unknown future IDs and unrelated workspaces still report unknown transaction.
    assert!(
        session
            .resolve(&canon_ws, "t099")
            .expect_err("unknown future tx")
            .contains("Unknown transaction t099")
    );
    assert!(
        session
            .resolve(&canon_other, "t003")
            .expect_err("unrelated workspace")
            .contains("Unknown transaction t003")
    );

    // 3. Floor baseline resolves, appears in list, and is suggested by previous_baseline_hint.
    assert_eq!(session.resolve(&canon_ws, "t003").expect("floor valid"), 3);
    let listed = session.list(&canon_ws);
    assert!(
        !listed.contains("t000")
            && listed.contains("t003")
            && listed.contains("post-eviction baseline")
            && listed.contains("t004")
            && listed.contains("f4.txt"),
        "{listed}"
    );

    let hint_plain = session
        .previous_baseline_hint(&canon_ws, 4)
        .expect("hint for earliest surviving tx");
    assert!(
        hint_plain.contains("pass target \"t003\"")
            && !hint_plain.contains("cannot be rolled back"),
        "{hint_plain}"
    );

    session
        .labels
        .insert((canon_ws.clone(), "post-evict".into()), 3);
    let hint_labeled = session
        .previous_baseline_hint(&canon_ws, 4)
        .expect("hint with floor label");
    assert!(
        hint_labeled.contains("pass target \"t003\"") && hint_labeled.contains("\"post-evict\""),
        "{hint_labeled}"
    );

    // 4. Executing diff on t004 shows the floor hint; diff & rollback on t003 succeed.
    let scope = restore::RestoreScope {
        norm_root: &norm_ws,
        canon_root: &canon_ws,
        allow_outside_cwd: false,
        extra_writable_dirs: &[],
    };
    let diff_t4 = Request {
        action: Action::Diff,
        _cwd: None,
        label: None,
        target: Some("t004".into()),
        paths: None,
        dry_run: false,
        force: false,
        plan_rev: None,
        session_id: None,
    }
    .execute(&mut session, scope, 9_800, cfg(), &LockConflicts::default())
    .expect("diff t004");
    assert!(
        diff_t4.contains("No changes since t004.") && diff_t4.contains("pass target \"t003\""),
        "{diff_t4}"
    );

    let diff_floor = Request {
        action: Action::Diff,
        _cwd: None,
        label: None,
        target: Some("t003".into()),
        paths: None,
        dry_run: false,
        force: false,
        plan_rev: None,
        session_id: None,
    }
    .execute(&mut session, scope, 9_800, cfg(), &LockConflicts::default())
    .expect("diff floor baseline");
    assert!(
        diff_floor.contains("f4.txt") && diff_floor.contains("+line-4"),
        "{diff_floor}"
    );

    let rb_floor = Request {
        action: Action::Rollback,
        _cwd: None,
        label: None,
        target: Some("t003".into()),
        paths: None,
        dry_run: false,
        force: false,
        plan_rev: None,
        session_id: None,
    }
    .execute(&mut session, scope, 9_800, cfg(), &LockConflicts::default())
    .expect("rollback floor baseline");
    assert!(
        rb_floor.contains("Restored 1 path(s)") && rb_floor.contains("f4.txt"),
        "{rb_floor}"
    );
    assert!(!canon_ws.join("f4.txt").exists());
    assert!(
        canon_ws.join("f1.txt").exists()
            && canon_ws.join("f2.txt").exists()
            && canon_ws.join("f3.txt").exists()
    );
}

#[test]
fn checkpoint_list_empty_workspace_hints_other_recorded_roots() {
    let dir = TestDir::new("checkpoint-list-cross-ws");
    let root_a = dir.path().join("repo_a");
    let root_b = dir.path().join("repo_b");
    let sub_a = root_a.join("subdir");
    let mut session = Session::open_in(&dir.path().join("private/tx"), 64 * 1024).expect("open");

    let empty = session.list(&sub_a);
    assert!(!empty.contains("Note:"), "{empty}");

    session.records.push_back(Record {
        id: 1,
        root: root_b.clone(),
        time_ms: 100,
        source: JournalSource::Apply,
        renames: Vec::new(),
        hook_batch: None,
        changes: Vec::new(),
        disk_bytes: 0,
    });
    session.records.push_back(Record {
        id: 2,
        root: root_b.clone(),
        time_ms: 200,
        source: JournalSource::Apply,
        renames: Vec::new(),
        hook_batch: None,
        changes: Vec::new(),
        disk_bytes: 0,
    });
    session.labels.insert((root_a.clone(), "start".into()), 0);

    let sub_listed = session.list(&sub_a);
    let posix_a = to_posix_path(&root_a.to_string_lossy());
    let posix_b = to_posix_path(&root_b.to_string_lossy());
    assert!(!posix_a.contains('\\') && !posix_b.contains('\\'));
    assert!(
        sub_listed.contains("Note:") && sub_listed.contains(&format!("{posix_a}, {posix_b}")),
        "{sub_listed}"
    );
    assert_eq!(
        sub_listed.matches(&posix_b).count(),
        1,
        "duplicate roots must be deduplicated: {sub_listed}"
    );

    let a_listed = session.list(&root_a);
    assert!(
        !a_listed.contains("Note:"),
        "workspace with labels should not emit cross-workspace note: {a_listed}"
    );
    let b_listed = session.list(&root_b);
    assert!(
        !b_listed.contains("Note:"),
        "workspace with records should not emit cross-workspace note: {b_listed}"
    );
}

#[tokio::test]
async fn checkpoint_cross_path_rename_rollback_protects_external_before_path() {
    fn set_readonly(path: &Path, readonly: bool) {
        let Ok(meta) = fs::metadata(path) else {
            return;
        };
        let mut perms = meta.permissions();
        perms.set_readonly(readonly);
        let _ = fs::set_permissions(path, perms);
    }

    struct ClearReadonly(Vec<PathBuf>);
    impl Drop for ClearReadonly {
        fn drop(&mut self) {
            for p in &self.0 {
                set_readonly(p, false);
            }
        }
    }

    let dir = TestDir::new("checkpoint-cross-path-rename");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let (norm_ws, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let mut session = Session::open_in(&dir.path().join("private/tx"), 64 * 1024).expect("open");

    let record_blob = |session: &mut Session, name: &str, bytes: &[u8]| -> Image {
        let mut p = PlannedWrite::new_write(canon_ws.join(name), name.to_string(), false);
        p.new_bytes = bytes.to_vec();
        session
            .record(&canon_ws, &[p], &[], &[])
            .expect("seed blob");
        session.records.back().expect("recorded").changes[0]
            .after
            .clone()
    };

    let scope = restore::RestoreScope {
        norm_root: &norm_ws,
        canon_root: &canon_ws,
        allow_outside_cwd: false,
        extra_writable_dirs: &[],
    };

    let orig_bytes = b"orig-v1\n";
    let moved_bytes = b"moved-v2\n";
    let external_bytes = b"external-new-before-file\n";
    let orig_img = record_blob(&mut session, "seed_orig.txt", orig_bytes);
    let moved_img = record_blob(&mut session, "seed_moved.txt", moved_bytes);

    let before_path = canon_ws.join("orig.txt");
    let after_path = canon_ws.join("moved.txt");
    let _ro_guard = ClearReadonly(vec![before_path.clone()]);
    fs::write(&after_path, moved_bytes).expect("seed moved");
    fs::write(&before_path, external_bytes).expect("seed external before_path");

    let cross_change = Change {
        before_path: before_path.clone(),
        after_path: after_path.clone(),
        before: orig_img.clone(),
        after: moved_img.clone(),
    };

    // Preflight restore budget must include external `before_path` bytes.
    let tight_budget = (orig_bytes.len() + moved_bytes.len()) as u64;
    assert!(
        restore::preflight_restore_size(
            &session,
            std::slice::from_ref(&cross_change),
            tight_budget,
        )
        .is_err(),
        "preflight budget must count external before_path bytes"
    );
    assert!(
        restore::preflight_restore_size(
            &session,
            std::slice::from_ref(&cross_change),
            tight_budget + external_bytes.len() as u64,
        )
        .is_ok(),
        "preflight budget should pass once external before_path bytes fit"
    );

    // 1. Non-force rollback refuses to overwrite externally created `before_path`, keeping both files intact.
    let conflict_err = restore::rollback(
        &mut session,
        scope,
        std::slice::from_ref(&cross_change),
        restore::RollbackOptions::default(),
        cfg(),
        &LockConflicts::default(),
    )
    .expect_err("non-force rollback must reject overwriting external before_path");
    assert!(
        conflict_err.contains("Rollback conflict") && conflict_err.contains("orig.txt"),
        "unexpected conflict error: {conflict_err}"
    );
    assert_eq!(
        fs::read(&before_path).expect("before intact"),
        external_bytes
    );
    assert_eq!(fs::read(&after_path).expect("after intact"), moved_bytes);

    let preview = restore::rollback(
        &mut session,
        scope,
        std::slice::from_ref(&cross_change),
        restore::RollbackOptions {
            dry_run: true,
            force: true,
            ..Default::default()
        },
        cfg(),
        &LockConflicts::default(),
    )
    .expect("preview forced rename over an occupied destination");
    assert!(preview.contains("-external-new-before-file"), "{preview}");
    assert!(preview.contains("+orig-v1"), "{preview}");
    assert!(preview.contains("-moved-v2"), "{preview}");
    assert_eq!(fs::read(&before_path).unwrap(), external_bytes);
    assert_eq!(fs::read(&after_path).unwrap(), moved_bytes);

    // 2. When external `before_path` is read-only, even `force: true` fails without deleting `before_path`
    //    and rolls back `after_path` cleanly.
    set_readonly(&before_path, true);
    let ro_err = restore::rollback(
        &mut session,
        scope,
        std::slice::from_ref(&cross_change),
        restore::RollbackOptions {
            force: true,
            ..Default::default()
        },
        cfg(),
        &LockConflicts::default(),
    )
    .expect_err("force rollback must fail on read-only external before_path");
    assert!(
        ro_err.contains("read-only") || ro_err.contains("Permission denied"),
        "unexpected readonly error: {ro_err}"
    );
    assert!(
        before_path.exists()
            && fs::metadata(&before_path)
                .expect("before meta")
                .permissions()
                .readonly(),
        "read-only external before_path must never be deleted or stripped of readonly attribute"
    );
    assert_eq!(
        fs::read(&before_path).expect("readonly before intact"),
        external_bytes
    );
    assert_eq!(
        fs::read(&after_path).expect("after rolled back intact"),
        moved_bytes
    );

    // 2b. External directory at `before_path` is rejected even under `force: true`.
    let ext_dir = canon_ws.join("external_dir");
    fs::create_dir(&ext_dir).expect("mkdir external_dir");
    fs::write(ext_dir.join("keep.txt"), b"keep\n").expect("seed keep");
    let after_for_dir = canon_ws.join("after_for_dir.txt");
    fs::write(&after_for_dir, moved_bytes).expect("seed after_for_dir");
    let dir_change = Change {
        before_path: ext_dir.clone(),
        after_path: after_for_dir.clone(),
        before: orig_img,
        after: moved_img,
    };
    let ext_dir_err = restore::rollback(
        &mut session,
        scope,
        &[dir_change],
        restore::RollbackOptions {
            force: true,
            ..Default::default()
        },
        cfg(),
        &LockConflicts::default(),
    )
    .expect_err("force rollback must never overwrite an external directory");
    assert!(
        ext_dir_err.contains("external directory"),
        "unexpected external dir error: {ext_dir_err}"
    );
    assert_eq!(
        fs::read(ext_dir.join("keep.txt")).expect("dir child intact"),
        b"keep\n"
    );
    assert_eq!(
        fs::read(&after_for_dir).expect("after_for_dir intact"),
        moved_bytes
    );

    // 3. `force: true` on a normal writable external `before_path` restores `before_path` and removes `after_path`.
    set_readonly(&before_path, false);
    let forced = restore::rollback(
        &mut session,
        scope,
        &[cross_change],
        restore::RollbackOptions {
            force: true,
            ..Default::default()
        },
        cfg(),
        &LockConflicts::default(),
    )
    .expect("force rollback over writable external file must succeed");
    assert!(forced.contains("Restored"), "{forced}");
    assert_eq!(fs::read(&before_path).expect("restored orig"), orig_bytes);
    assert!(!after_path.exists());

    // 4a. Chained cross-path rename rollback (`a.txt -> b.txt` and `b.txt -> c.txt`) in reverse order
    //     recognizes `b.txt` as vacated in-batch and restores both files atomically.
    let chain_a = canon_ws.join("chain_a.txt");
    let chain_b = canon_ws.join("chain_b.txt");
    let chain_c = canon_ws.join("chain_c.txt");
    let img_a = record_blob(&mut session, "seed_a.txt", b"a-orig\n");
    let img_b = record_blob(&mut session, "seed_b.txt", b"b-mid\n");
    let img_c = record_blob(&mut session, "seed_c.txt", b"c-final\n");
    fs::write(&chain_b, b"b-mid\n").expect("seed chain_b");
    fs::write(&chain_c, b"c-final\n").expect("seed chain_c");
    let c_ab = Change {
        before_path: chain_a.clone(),
        after_path: chain_b.clone(),
        before: img_a,
        after: img_b.clone(),
    };
    let c_bc = Change {
        before_path: chain_b.clone(),
        after_path: chain_c.clone(),
        before: img_b,
        after: img_c,
    };
    let chain_ok = restore::rollback(
        &mut session,
        scope,
        &[c_bc, c_ab],
        restore::RollbackOptions::default(),
        cfg(),
        &LockConflicts::default(),
    )
    .expect("chained cross-path rename rollback must succeed");
    assert!(chain_ok.contains("Restored"), "{chain_ok}");
    assert_eq!(fs::read(&chain_a).expect("chain_a restored"), b"a-orig\n");
    assert_eq!(fs::read(&chain_b).expect("chain_b restored"), b"b-mid\n");
    assert!(!chain_c.exists());

    // 4b. End-to-end sequential `a.txt -> b.txt -> c.txt` plus pure case-only rename rollback.
    let e2e = dir.path().join("e2e");
    fs::create_dir_all(&e2e).expect("mkdir e2e");
    let (_, canon_e2e) = crate::commit::fs_ops::anchor_workspace_boundary(&e2e);
    fs::write(e2e.join("a.txt"), "chain-start\n").expect("seed a");
    fs::write(e2e.join("CaseName.txt"), "case-start\n").expect("seed CaseName");
    checkpoint(&e2e, json!({"action": "mark", "label": "base"})).await;
    apply(&e2e, json!([{"path": "a.txt", "rename_to": "b.txt"}])).await;
    apply(
        &e2e,
        json!([
            {"path": "b.txt", "rename_to": "c.txt"},
            {"path": "CaseName.txt", "rename_to": "casename.txt"}
        ]),
    )
    .await;
    assert_eq!(
        crate::commit::fs_ops::resolve_actual_disk_path(&canon_e2e.join("CaseName.txt")),
        Some(canon_e2e.join("casename.txt"))
    );
    let mut clipped = cfg();
    clipped.inline_max_bytes = 64;
    let (out, mutation) = run_checkpoint_with_services_and_mutation(
        json!({"action": "rollback", "target": "base"}),
        &e2e,
        clipped,
        &[],
        None,
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.len() <= 64);
    for name in ["a.txt", "c.txt", "CaseName.txt", "casename.txt"] {
        assert!(
            mutation
                .changed_paths
                .iter()
                .any(|path| path.file_name() == Some(name.as_ref())),
            "missing {name} from rollback mutation {:?}",
            mutation.changed_paths
        );
    }
    assert!(
        !mutation.renamed_paths.is_empty(),
        "rollback rename facts must be preserved in MutationSet: {:?}",
        mutation
    );
    assert_eq!(
        fs::read(e2e.join("a.txt")).expect("e2e a restored"),
        b"chain-start\n"
    );
    assert!(!e2e.join("b.txt").exists() && !e2e.join("c.txt").exists());
    assert_eq!(
        fs::read(e2e.join("CaseName.txt")).expect("e2e CaseName restored"),
        b"case-start\n"
    );
    assert_eq!(
        crate::commit::fs_ops::resolve_actual_disk_path(&canon_e2e.join("casename.txt")),
        Some(canon_e2e.join("CaseName.txt"))
    );
}

#[tokio::test]
async fn checkpoint_target_last_and_rollback_range_summary() {
    let extract_tx = |text: &str| -> String {
        text.split("[tx: ")
            .nth(1)
            .expect("tx badge")
            .split(']')
            .next()
            .expect("tx id")
            .to_owned()
    };

    let dir = TestDir::new("checkpoint-target-last");
    let root = dir.path();
    fs::write(root.join("a.txt"), "a0\n").expect("seed a");
    fs::write(root.join("b.txt"), "b0\n").expect("seed b");
    fs::write(root.join("c.txt"), "c0\n").expect("seed c");

    // 1. Empty workspace rejects `target: "last"` and `mark` forbids reserved label `"last"`.
    let empty_err =
        run_checkpoint(json!({"action": "rollback", "target": "last"}), root, cfg()).await;
    assert!(
        empty_err.is_error && empty_err.text.contains("No transactions"),
        "expected empty workspace error: {}",
        empty_err.text
    );
    let reserved_mark =
        run_checkpoint(json!({"action": "mark", "label": "last"}), root, cfg()).await;
    assert!(
        reserved_mark.is_error && reserved_mark.text.contains("last"),
        "expected reserved mark error: {}",
        reserved_mark.text
    );

    // 2. Apply three transactions and inspect/roll back `target: "last"`.
    let tx1 = extract_tx(
        &apply(
            root,
            json!([{"path": "a.txt", "target": "a0", "replacement": "a1"}]),
        )
        .await,
    );
    let tx2 = extract_tx(
        &apply(
            root,
            json!([{"path": "b.txt", "target": "b0", "replacement": "b1"}]),
        )
        .await,
    );
    let tx3 = extract_tx(
        &apply(
            root,
            json!([{"path": "c.txt", "target": "c0", "replacement": "c1"}]),
        )
        .await,
    );

    let diff_last = checkpoint(root, json!({"action": "diff", "target": "last"})).await;
    assert!(
        diff_last.contains("c.txt") && !diff_last.contains("a.txt") && !diff_last.contains("b.txt"),
        "diff target=last must isolate latest tx: {diff_last}"
    );

    let dry_last = checkpoint(
        root,
        json!({"action": "rollback", "target": "last", "dry_run": true}),
    )
    .await;
    assert!(
        dry_last.contains("Would restore 1 path(s)")
            && dry_last.contains(&format!("Would roll back {tx3} ({tx2} kept)")),
        "unexpected dry-run range summary: {dry_last}"
    );

    let rb_last = checkpoint(root, json!({"action": "rollback", "target": "last"})).await;
    assert!(
        rb_last.contains("Restored 1 path(s)")
            && rb_last.contains(&format!("Rolled back {tx3} ({tx2} kept)")),
        "unexpected real rollback range summary: {rb_last}"
    );
    assert_eq!(fs::read_to_string(root.join("a.txt")).expect("a"), "a1\n");
    assert_eq!(fs::read_to_string(root.join("b.txt")).expect("b"), "b1\n");
    assert_eq!(fs::read_to_string(root.join("c.txt")).expect("c"), "c0\n");

    // 3. Multi-transaction rollback across a range reports `tFirst..=tLast (tBase kept)`.
    let tx_rb = extract_tx(&rb_last);
    let rb_multi = checkpoint(root, json!({"action": "rollback", "target": tx1})).await;
    assert!(
        rb_multi.contains(&format!("Rolled back {tx2}..={tx_rb} ({tx1} kept)")),
        "unexpected multi-tx rollback range summary: {rb_multi}"
    );
    assert_eq!(fs::read_to_string(root.join("a.txt")).expect("a"), "a1\n");
    assert_eq!(fs::read_to_string(root.join("b.txt")).expect("b"), "b0\n");

    // 4. Single-transaction workspace rolling back `target: "last"` reports `(initial baseline kept)`.
    let single_dir = TestDir::new("checkpoint-target-last-single");
    let single_root = single_dir.path();
    fs::write(single_root.join("only.txt"), "orig\n").expect("seed only");
    let only_tx = extract_tx(
        &apply(
            single_root,
            json!([{"path": "only.txt", "target": "orig", "replacement": "changed"}]),
        )
        .await,
    );
    let rb_only = checkpoint(single_root, json!({"action": "rollback", "target": "last"})).await;
    assert!(
        rb_only.contains(&format!("Rolled back {only_tx} (initial baseline kept)")),
        "expected initial baseline kept: {rb_only}"
    );
    assert_eq!(
        fs::read_to_string(single_root.join("only.txt")).expect("only restored"),
        "orig\n"
    );

    // 5. `target: "initial"` resolves to `t000` when floor == 0.
    let init_dir = TestDir::new("checkpoint-target-initial");
    let init_root = init_dir.path();
    fs::write(init_root.join("init.txt"), "v0\n").expect("seed init");
    let init_tx1 = extract_tx(
        &apply(
            init_root,
            json!([{"path": "init.txt", "target": "v0", "replacement": "v1"}]),
        )
        .await,
    );
    let init_tx2 = extract_tx(
        &apply(
            init_root,
            json!([{"path": "init.txt", "target": "v1", "replacement": "v2"}]),
        )
        .await,
    );
    let rb_init = checkpoint(
        init_root,
        json!({"action": "rollback", "target": "initial"}),
    )
    .await;
    assert!(
        rb_init.contains(&format!(
            "Rolled back {init_tx1}..={init_tx2} (initial baseline kept)"
        )),
        "unexpected initial rollback summary: {rb_init}"
    );
    assert_eq!(
        fs::read_to_string(init_root.join("init.txt")).expect("init restored"),
        "v0\n"
    );
}

#[tokio::test]
async fn checkpoint_rollback_surfaces_lock_diagnostics_on_windows_file_lock() {
    use crate::services::LockOwner;
    use std::future::Future;
    use std::os::windows::fs::OpenOptionsExt;
    use std::pin::Pin;

    struct FakeLockDiagnostics;
    impl LockDiagnostics for FakeLockDiagnostics {
        fn owners<'a>(
            &'a self,
            _path: &'a Path,
        ) -> Pin<Box<dyn Future<Output = Vec<LockOwner>> + Send + 'a>> {
            Box::pin(async {
                vec![LockOwner {
                    pid: 4242,
                    process_name: "cargo.exe".to_string(),
                    job_id: Some("job-99".to_string()),
                }]
            })
        }
    }

    let dir = TestDir::new("checkpoint-lock-diag");
    let root = dir.path();
    let target = root.join("locked.rs");
    fs::write(&target, "fn before() {}\n").expect("seed locked.rs");
    checkpoint(root, json!({"action": "mark", "label": "base"})).await;
    apply(
        root,
        json!([{"path": "locked.rs", "target": "before", "replacement": "after"}]),
    )
    .await;

    let hold = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&target)
        .expect("acquire exclusive handle");
    let diag = FakeLockDiagnostics;
    let out = run_checkpoint_with_services(
        json!({"action": "rollback", "target": "base"}),
        root,
        cfg(),
        &[],
        Some(&diag),
    )
    .await;
    drop(hold);

    assert!(out.is_error, "locked rollback must fail: {}", out.text);
    assert!(
        out.text
            .contains("File lock: cargo.exe (PID 4242, job_id: job-99)"),
        "expected formatted LockDiagnostics in rollback error: {}",
        out.text
    );
    let structured = out
        .structured_content
        .as_ref()
        .expect("expected structured file_locks payload");
    assert_eq!(structured["file_locks"][0]["pid"], 4242);
    assert_eq!(structured["file_locks"][0]["job_id"], "job-99");
}

#[test]
fn checkpoint_floor_bump_purges_expired_records_blobs_and_reclaims_quota() {
    let dir = TestDir::new("checkpoint-floor-purge");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let (_, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let journal_dir = dir.path().join("private/journal");
    let mut session = Session::open_in(&journal_dir, 4_096).expect("open session");

    let mk_plan = |name: &str, bytes: Vec<u8>| {
        let mut plan = PlannedWrite::new_write(canon_ws.join(name), name.to_string(), false);
        plan.new_bytes = bytes;
        plan
    };

    session
        .record(&canon_ws, &[mk_plan("a.bin", vec![b'a'; 1_000])], &[], &[])
        .expect("tx1");
    session
        .record(&canon_ws, &[mk_plan("b.bin", vec![b'b'; 1_000])], &[], &[])
        .expect("tx2");
    session
        .labels
        .insert((canon_ws.clone(), "base".to_string()), 1);
    assert_eq!(session.records.len(), 2);
    assert!(session.bytes >= 2_000);
    assert!(!session.blobs.is_empty());

    // Oversized transaction fails storage and advances `floor`, purging all `< floor` records & blobs.
    let err = session
        .record(
            &canon_ws,
            &[mk_plan("huge.bin", vec![b'z'; 8_192])],
            &[],
            &[],
        )
        .expect_err("oversized tx must fail storage");
    assert_eq!(err.kind(), io::ErrorKind::Other);
    assert_eq!(session.floor, 3);
    assert!(session.records.is_empty(), "expired records must be purged");
    assert!(session.labels.is_empty(), "expired labels must be purged");
    assert!(session.blobs.is_empty(), "dead blobs must be reclaimed");
    assert_eq!(session.bytes, 0, "quota bytes must be reclaimed");

    // Verify no dead blob files remain on disk under the session directory (only owner.lock).
    let remaining_blobs: Vec<_> = fs::read_dir(&session.dir)
        .expect("read session dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name() != "owner.lock")
        .collect();
    assert!(
        remaining_blobs.is_empty(),
        "dead blob files left behind: {remaining_blobs:?}"
    );

    // Verify reclaimed quota allows a fresh small transaction to succeed.
    let next_id = session
        .record(&canon_ws, &[mk_plan("c.bin", vec![b'c'; 3_000])], &[], &[])
        .expect("reclaimed quota should accept new tx");
    assert_eq!(next_id, 4);
    assert_eq!(session.records.len(), 1);
}

#[tokio::test]
async fn checkpoint_tracks_mixed_case_children_of_new_nested_directories() {
    let dir = TestDir::new("checkpoint-created-dir-case");
    let root = dir.path();
    fs::write(root.join("source.ts"), "source").unwrap();
    let (out, mutation) = crate::run_apply_edits_with_services_and_mutation(
        json!({"edits":[
            {"path":"src/Lib/a.ts","create":"a"},
            {"path":"SRC/lib/b.ts","create":"b"},
            {"path":"source.ts","rename_to":"Src/moved.ts"}
        ]}),
        root,
        cfg(),
        None,
        crate::EditServices::default(),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(mutation.created_paths.len(), 3);
    for path in &mutation.created_paths {
        assert_eq!(path, &canonicalize_best_effort(path));
    }
    checkpoint(root, json!({"action":"rollback","target":"last"})).await;
    assert_eq!(fs::read(root.join("source.ts")).unwrap(), b"source");
    assert!(!root.join("src").exists());
}

#[tokio::test]
async fn checkpoint_rollback_keeps_distinct_new_directories_separate() {
    let dir = TestDir::new("checkpoint-distinct-new-dirs");
    let root = dir.path();
    apply(
        root,
        json!([
            {"path":"K/one.ts", "create":"one"},
            {"path":"K/two.ts", "create":"two"}
        ]),
    )
    .await;
    let partial = checkpoint(
        root,
        json!({
            "action":"rollback", "target":"last", "dry_run":true, "paths":["K", "K/one.ts"]
        }),
    )
    .await;
    assert!(partial.contains("Would restore 2 path(s)"), "{partial}");
    assert!(!partial.contains('K'), "{partial}");
    let preview = checkpoint(
        root,
        json!({
            "action":"rollback", "target":"last", "dry_run":true, "force":true
        }),
    )
    .await;
    assert_eq!(preview.matches("(directory)").count(), 2, "{preview}");
    checkpoint(root, json!({"action":"rollback", "target":"last"})).await;
    assert!(!root.join("K").exists());
    assert!(!root.join("K").exists());
}

#[tokio::test]
async fn rollback_keeps_an_external_copy_beside_an_edited_lookalike_directory() {
    let dir = TestDir::new("checkpoint-distinct-parents");
    let root = dir.path();
    fs::create_dir(root.join("K")).unwrap();
    fs::write(root.join("K/a.ts"), "manual").unwrap();
    // A missing leaf cannot borrow its spelling from a separate directory entry.
    let cases = crate::commit::fs_ops::DirCaseCache::default();
    assert!(cases.resolve_actual_disk_path(&root.join("K")).is_none());
    assert!(crate::commit::fs_ops::resolve_actual_disk_path(&root.join("K")).is_none());
    apply(
        root,
        json!([
            {"path":"K/new.ts", "create":"new"},
            {"path":"K/a.ts", "target":"manual", "replacement":"tool"}
        ]),
    )
    .await;
    fs::write(root.join("K/a.ts"), "tool").unwrap();
    let out = run_checkpoint(json!({"action":"rollback", "target":"last"}), root, cfg()).await;
    assert!(
        out.is_error && out.text.contains("untracked"),
        "{}",
        out.text
    );
    assert_eq!(fs::read(root.join("K/new.ts")).unwrap(), b"new");
    assert_eq!(fs::read(root.join("K/a.ts")).unwrap(), b"tool");
    assert_eq!(fs::read(root.join("K/a.ts")).unwrap(), b"tool");

    fs::rename(root.join("K/a.ts"), root.join("copy.ts")).unwrap();
    checkpoint(root, json!({"action":"rollback", "target":"last"})).await;
    assert_eq!(fs::read(root.join("K/a.ts")).unwrap(), b"manual");
    assert_eq!(fs::read(root.join("copy.ts")).unwrap(), b"tool");
    assert!(!root.join("K").exists());
}

#[test]
fn reloaded_checkpoint_uses_original_creation_spelling_after_a_manual_rename() {
    let dir = TestDir::new("checkpoint-legacy-dir-case");
    let root = canonicalize_best_effort(dir.path()).join("ws");
    let store = dir.path().join("checkpoints/ws/tx");
    fs::create_dir_all(root.join("src/Lib")).unwrap();
    fs::write(root.join("src/Lib/b.ts"), "b").unwrap();
    let open = || Session::open_persistent_in(&store, &root, 64 * 1024).unwrap();
    // Emulate a legacy commit recorded with the requested paths, before alignment.
    let dirs = [root.join("src"), root.join("SRC/Lib")];
    let mut plan = PlannedWrite::new_write(root.join("SRC/lib/b.ts"), "SRC/lib/b.ts".into(), true);
    plan.new_bytes = b"b".to_vec();
    open().record(&root, &[plan], &dirs, &[]).unwrap();
    restore::verify_committed_images(&open().records[0].changes).unwrap();

    // When the parent cannot be verified, a reload must not redirect the child.
    fs::rename(root.join("src"), root.join("unrelated")).unwrap();
    let missing = open();
    let child = missing.records[0].changes.last().unwrap();
    assert_eq!(child.after_path, root.join("SRC/lib/b.ts"));
    assert!(restore::verify_committed_images(&missing.records[0].changes).is_err());
    drop(missing);
    fs::rename(root.join("unrelated"), root.join("src")).unwrap();

    fs::rename(root.join("src"), root.join("SRC")).unwrap();
    let reloaded = open();
    let child = reloaded.records[0].changes.last().unwrap();
    assert_eq!(child.after_path, root.join("src/Lib/b.ts"));
    assert!(restore::verify_committed_images(std::slice::from_ref(child)).is_err());
}

#[tokio::test]
async fn rollback_checks_parent_spelling_without_rejecting_mixed_case_input() {
    let dir = TestDir::new("rollback-parent-case");
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    apply(root, json!([{"path":"sRC/widget.ts","create":"value"}])).await;
    let (_, canon) = crate::commit::fs_ops::anchor_workspace_boundary(root);
    let changes = registry::with_session_for_scope(&canon, None, |s| {
        Ok(s.records.back().unwrap().changes.clone())
    })
    .unwrap();
    restore::verify_committed_images(&changes).expect("the planner recorded the real spelling");
    fs::rename(root.join("src"), root.join("Src")).unwrap();

    let inline = restore::verify_committed_images(&changes);
    let out = run_checkpoint(json!({"action":"rollback","target":"last"}), root, cfg()).await;
    assert!(inline.is_err() && out.is_error, "{inline:?}, {}", out.text);
    assert_eq!(fs::read(root.join("Src/widget.ts")).unwrap(), b"value");
}

#[tokio::test]
async fn checkpoint_preserves_manual_case_rename_across_followup_edits() {
    let dir = TestDir::new("checkpoint-case-continuity");
    let root = dir.path();
    fs::write(root.join("old.ts"), "v0").unwrap();
    checkpoint(root, json!({"action":"mark","label":"base"})).await;
    apply(
        root,
        json!([
            {"path":"old.ts","target":"v0","replacement":"v1"},
            {"path":"new.ts","create":"v1"}
        ]),
    )
    .await;
    for (from, to) in [("old.ts", "Old.ts"), ("new.ts", "New.ts")] {
        fs::rename(root.join(from), root.join(to)).unwrap();
    }
    let rollback = json!({"action":"rollback","target":"base"});
    let first = run_checkpoint(rollback.clone(), root, cfg()).await;
    assert!(
        first.is_error && first.text.contains("conflict"),
        "{}",
        first.text
    );
    apply(
        root,
        json!([
            {"path":"Old.ts","target":"v1","replacement":"v2"},
            {"path":"new.ts","target":"v1","replacement":"v2"}
        ]),
    )
    .await;
    for name in ["Old.ts", "New.ts"] {
        let mut selected = rollback.clone();
        selected["paths"] = json!([name]);
        for dry in [true, false] {
            selected["dry_run"] = json!(dry);
            let conflict = run_checkpoint(selected.clone(), root, cfg()).await;
            assert!(
                conflict.is_error && conflict.text.contains("between transactions"),
                "{}",
                conflict.text
            );
        }
        assert_eq!(fs::read(root.join(name)).unwrap(), b"v2");
    }
    checkpoint(
        root,
        json!({"action":"rollback","target":"base","force":true}),
    )
    .await;
    assert_eq!(fs::read(root.join("old.ts")).unwrap(), b"v0");
    assert!(!root.join("new.ts").exists());
}

#[tokio::test]
async fn checkpoint_force_rollback_restores_external_windows_filename_casing() {
    let dir = TestDir::new("checkpoint-force-casing");
    let root = dir.path();
    let (_, canon_root) = crate::commit::fs_ops::anchor_workspace_boundary(root);
    let upper = root.join("Foo.rs");
    let lower = root.join("foo.rs");
    let hop = root.join("foo_case_hop.rs");

    fs::write(&upper, "fn v1() {}\n").expect("seed Foo.rs");
    checkpoint(root, json!({"action": "mark", "label": "base"})).await;
    apply(
        root,
        json!([{"path": "Foo.rs", "target": "v1", "replacement": "v2"}]),
    )
    .await;

    // 1. External tool renames `Foo.rs` -> `foo.rs` (keeping modified content `v2`).
    fs::rename(&upper, &hop).expect("rename to hop");
    fs::rename(&hop, &lower).expect("rename to lowercase");
    assert_eq!(
        crate::commit::fs_ops::resolve_actual_disk_path(&canon_root.join("Foo.rs")),
        Some(canon_root.join("foo.rs"))
    );

    let conflict =
        run_checkpoint(json!({"action": "rollback", "target": "base"}), root, cfg()).await;
    assert!(
        conflict.is_error && conflict.text.contains("Rollback conflict"),
        "non-force rollback must reject external casing change: {}",
        conflict.text
    );

    let forced = checkpoint(
        root,
        json!({"action": "rollback", "target": "base", "force": true}),
    )
    .await;
    assert!(forced.contains("Restored"), "{forced}");
    assert_eq!(
        fs::read_to_string(&upper).expect("content restored"),
        "fn v1() {}\n"
    );
    assert_eq!(
        crate::commit::fs_ops::resolve_actual_disk_path(&canon_root.join("foo.rs")),
        Some(canon_root.join("Foo.rs")),
        "force rollback must restore original filename casing Foo.rs"
    );

    // 2. External tool renames `Foo.rs` -> `foo.rs` AND leaves content equal to `before` (`v1`).
    checkpoint(root, json!({"action": "mark", "label": "base2"})).await;
    apply(
        root,
        json!([{"path": "Foo.rs", "target": "v1", "replacement": "v3"}]),
    )
    .await;
    fs::write(&upper, "fn v1() {}\n").expect("external revert content");
    fs::rename(&upper, &hop).expect("rename to hop 2");
    fs::rename(&hop, &lower).expect("rename to lowercase 2");
    assert_eq!(
        crate::commit::fs_ops::resolve_actual_disk_path(&canon_root.join("Foo.rs")),
        Some(canon_root.join("foo.rs"))
    );

    let forced_same_bytes = checkpoint(
        root,
        json!({"action": "rollback", "target": "base2", "force": true}),
    )
    .await;
    assert!(
        forced_same_bytes.contains("Restored"),
        "{forced_same_bytes}"
    );
    assert_eq!(
        crate::commit::fs_ops::resolve_actual_disk_path(&canon_root.join("foo.rs")),
        Some(canon_root.join("Foo.rs")),
        "force rollback must still restore Foo.rs casing even when file content already matches"
    );
}

#[tokio::test]
async fn checkpoint_mark_rejects_reserved_initial_and_rollback_initial_hits_t000() {
    let dir = TestDir::new("checkpoint-mark-initial-reserved");
    let root = dir.path();
    fs::write(root.join("file.txt"), "v0\n").expect("seed file.txt");

    let reserved = run_checkpoint(json!({"action": "mark", "label": "initial"}), root, cfg()).await;
    assert!(
        reserved.is_error
            && reserved.text.contains("\"initial\"")
            && reserved.text.contains("\"last\""),
        "mark with reserved label \"initial\" must fail mentioning both \"initial\" and \"last\": {}",
        reserved.text
    );

    apply(
        root,
        json!([{"path": "file.txt", "target": "v0", "replacement": "v1"}]),
    )
    .await;
    apply(
        root,
        json!([{"path": "file.txt", "target": "v1", "replacement": "v2"}]),
    )
    .await;
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).expect("read v2"),
        "v2\n"
    );

    let rb = checkpoint(root, json!({"action": "rollback", "target": "initial"})).await;
    assert!(
        rb.contains("initial baseline kept"),
        "expected rollback to initial baseline t000: {rb}"
    );
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).expect("restored to v0"),
        "v0\n"
    );

    // Defense-in-depth: even if a label named `"initial"` existed in `Session.labels`,
    // `Session::resolve` still resolves `"initial"` to `0` (`t000`).
    let ws = dir.path().join("defense_ws");
    fs::create_dir_all(&ws).expect("mkdir defense_ws");
    let (_, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let mut session = Session::open_in(&dir.path().join("private/tx"), 64 * 1024).expect("open");
    session
        .labels
        .insert((canon_ws.clone(), "initial".into()), 2);
    assert_eq!(
        session
            .resolve(&canon_ws, "initial")
            .expect("resolve initial"),
        0
    );
}

#[tokio::test]
async fn checkpoint_rejects_legacy_dry_run_key_loudly() {
    let dir = TestDir::new("checkpoint-legacy-key");
    let root = dir.path();
    fs::write(root.join("a.txt"), "v0\n").expect("seed a.txt");
    apply(
        root,
        json!([{"path": "a.txt", "target": "v0", "replacement": "v1"}]),
    )
    .await;

    let out = run_checkpoint(
        json!({"action": "rollback", "target": "last", "dryRun": true}),
        root,
        cfg(),
    )
    .await;
    assert!(
        out.is_error
            && out
                .text
                .contains("Unknown parameter 'dryRun' (did you mean 'dry_run'?)"),
        "expected loud dryRun hint: {}",
        out.text
    );
}

#[tokio::test]
async fn single_tx_replace_file_with_different_case_dir_rolls_back_cleanly() {
    let dir = TestDir::new("single-tx-case-dir-rollback");
    let root = dir.path();
    let orig_bytes = b"original-foo-payload\r\n";
    fs::write(root.join("foo"), orig_bytes).expect("seed foo");

    apply(
        root,
        json!([
            { "path": "foo", "delete": true },
            { "path": "FOO/bar.txt", "create": "child\n" }
        ]),
    )
    .await;
    assert!(root.join("FOO/bar.txt").is_file());
    assert!(
        fs::symlink_metadata(root.join("FOO"))
            .expect("dir meta")
            .is_dir()
    );

    checkpoint(root, json!({ "action": "rollback", "target": "last" })).await;
    assert!(!root.join("FOO/bar.txt").exists());
    let restored_meta = fs::symlink_metadata(root.join("foo")).expect("restored foo meta");
    assert!(
        restored_meta.is_file(),
        "foo must be restored as a regular file"
    );
    assert_eq!(
        fs::read(root.join("foo")).expect("read restored foo"),
        orig_bytes
    );
    let names: Vec<String> = fs::read_dir(root)
        .expect("read_dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["foo".to_string()]);
}

#[tokio::test]
async fn checkpoint_dir_commit_failure_invalidates_workspace_ast_cache() {
    use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
    use std::sync::Arc;

    fn set_file_readonly(path: &Path, readonly: bool) {
        let mut perms = fs::metadata(path).expect("meta").permissions();
        perms.set_readonly(readonly);
        fs::set_permissions(path, perms).expect("set_permissions");
    }

    let dir = TestDir::new("checkpoint-dir-commit-fail-cache");
    let root = dir.path();
    let b_path = root.join("b.rs");
    let a_path = root.join("sub").join("a.rs");
    fs::write(&b_path, "pub fn b() -> i32 { 1 }\n").expect("seed b.rs");

    let engine: &'static WorkspaceEngine = Box::leak(Box::new(WorkspaceEngine::new_default()));
    let iso_cfg = ToolRuntimeConfig {
        workspace_engine: Some(engine),
        ..Default::default()
    };
    let applied = crate::run_apply_edits(
        json!({
            "edits": [
                { "path": "sub/a.rs", "create": "pub fn a() -> i32 { 2 }\n" },
                { "path": "b.rs", "target": "1", "replacement": "2" }
            ]
        }),
        root,
        iso_cfg,
    )
    .await;
    assert!(!applied.is_error, "{}", applied.text);

    for path in [&a_path, &b_path] {
        let src = fs::read_to_string(path).expect("read rs");
        let fp = FileFingerprint::from_path(path).expect("fp");
        engine
            .ast_cache()
            .put_outline(path, fp, Arc::from(src), Arc::from([]));
    }
    assert!(engine.ast_cache().approx_bytes() > 0);

    set_file_readonly(&b_path, true);
    let rb = run_checkpoint(
        json!({ "action": "rollback", "target": "last" }),
        root,
        iso_cfg,
    )
    .await;
    set_file_readonly(&b_path, false);

    assert!(rb.is_error, "rollback over readonly b.rs must fail");
    assert_eq!(
        engine.ast_cache().approx_bytes(),
        0,
        "directory commit recovery failure must invalidate cached paths"
    );
}

#[tokio::test]
async fn checkpoint_lock_wait_does_not_block_has_active_checkpoints() {
    use crate::commit::file_lock::acquire_for_paths_with_timeout;
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = TestDir::new("checkpoint-lock-wait-nonblocking");
    let root = dir.path();
    let target = root.join("locked.txt");
    fs::write(&target, "v0\n").expect("seed locked.txt");
    apply(
        root,
        json!([{ "path": "locked.txt", "target": "v0", "replacement": "v1" }]),
    )
    .await;

    let lock_guard = acquire_for_paths_with_timeout(&[target.as_path()], Duration::from_secs(5))
        .expect("acquire test file lock");
    let root_owned = root.to_path_buf();
    let rb_handle = tokio::spawn(async move {
        run_checkpoint(
            json!({ "action": "rollback", "target": "last" }),
            &root_owned,
            cfg(),
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !rb_handle.is_finished(),
        "rollback must still be blocked waiting on file lock"
    );

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(crate::has_active_checkpoints());
    });
    let active = rx.recv_timeout(Duration::from_millis(100)).expect(
        "has_active_checkpoints must return in <100ms without blocking on checkpoint lock wait",
    );
    assert!(active);

    drop(lock_guard);
    let rb_out = rb_handle.await.expect("join rollback task");
    assert!(!rb_out.is_error, "rollback should succeed: {}", rb_out.text);
    assert_eq!(
        fs::read_to_string(&target).expect("read restored target"),
        "v0\n"
    );
}

fn read_workspace_snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if path.is_file() {
                out.insert(name, fs::read(&path).expect("read ws file"));
            }
        }
    }
    out
}

fn assert_journal_session_invariants(
    session: &Session,
    canon_root: &Path,
    model_labels: &BTreeMap<String, u64>,
) {
    assert!(
        session.bytes <= session.limit,
        "quota exceeded: bytes={} > limit={}",
        session.bytes,
        session.limit
    );

    let mut expected_blobs: BTreeMap<String, usize> = BTreeMap::new();
    let mut expected_records_bytes = 0usize;
    for r in &session.records {
        expected_records_bytes += r.disk_bytes;
        for hash in r.blob_hashes() {
            *expected_blobs.entry(hash.to_owned()).or_insert(0) += 1;
        }
    }
    assert_eq!(
        session.blobs.len(),
        expected_blobs.len(),
        "blob map length mismatch: {:?} vs {:?}",
        session.blobs.keys().collect::<Vec<_>>(),
        expected_blobs.keys().collect::<Vec<_>>()
    );
    let mut expected_blob_bytes = 0usize;
    for (hash, expected_refs) in &expected_blobs {
        let (size, actual_refs) = session
            .blobs
            .get(hash)
            .copied()
            .unwrap_or_else(|| panic!("missing blob {hash}"));
        assert_eq!(
            actual_refs, *expected_refs,
            "blob refcount mismatch for {hash}"
        );
        expected_blob_bytes += size;
    }
    let pending_bytes: usize = session.pending_deletions.values().sum();
    assert_eq!(
        session.bytes,
        expected_records_bytes + expected_blob_bytes + pending_bytes,
        "session.bytes accounting mismatch"
    );

    // Check actual files on disk inside session.dir.
    let mut disk_file_count = 0usize;
    let mut disk_non_lock_bytes = 0usize;
    let mut disk_names = BTreeSet::new();
    for entry in fs::read_dir(&session.dir).expect("read session.dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry.metadata().expect("entry metadata");
        disk_file_count += 1;
        if name != "owner.lock" {
            disk_non_lock_bytes += meta.len() as usize;
            disk_names.insert((name, meta.len() as usize));
        }
    }
    assert_eq!(
        disk_file_count,
        1 + session.records.len() + session.blobs.len() + session.pending_deletions.len(),
        "on-disk journal file count mismatch"
    );
    assert_eq!(
        disk_non_lock_bytes, session.bytes,
        "on-disk byte sum mismatch"
    );
    for r in &session.records {
        let rname = format!("t{:03}.json", r.id);
        assert!(
            disk_names.contains(&(rname.clone(), r.disk_bytes)),
            "missing/sized-wrong record file {rname}"
        );
    }
    for (hash, (size, _)) in &session.blobs {
        assert!(
            disk_names.contains(&(hash.clone(), *size)),
            "missing/sized-wrong blob file {hash}"
        );
    }

    // `resolve` must never cross `floor`.
    for id in 0..=session.latest {
        let target = format!("t{id:03}");
        if id < session.floor {
            assert!(
                session.resolve(canon_root, &target).is_err(),
                "resolve crossed floor for {target} (floor={})",
                session.floor
            );
        }
    }
    if session.floor > 0 {
        assert!(
            session.resolve(canon_root, "initial").is_err(),
            "initial must expire once floor > 0"
        );
    }
    for (lbl, anchor) in model_labels {
        if *anchor < session.floor {
            assert!(
                !session
                    .labels
                    .contains_key(&(canon_root.to_path_buf(), lbl.clone())),
                "expired label {lbl} (anchor={anchor}) survived floor={}",
                session.floor
            );
            assert!(session.resolve(canon_root, lbl).is_err());
        } else {
            assert_eq!(session.resolve(canon_root, lbl), Ok(*anchor));
        }
    }
}

#[derive(Debug, Clone)]
enum JournalModelStep {
    Create {
        file: usize,
        len: usize,
        fill: u8,
    },
    Modify {
        file: usize,
        len: usize,
        fill: u8,
    },
    Delete {
        file: usize,
    },
    Rename {
        src: usize,
        dst: usize,
    },
    Mark,
    Expire {
        numerator: usize,
    },
    Rollback {
        target_pick: usize,
        path_pick: Option<usize>,
        force: bool,
    },
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn checkpoint_journal_state_machine_matches_memory_snapshot_model(
        limit in 2200usize..3800usize,
        seed_mask in 0u8..16u8,
        steps in prop::collection::vec(
            prop_oneof![
                (0usize..4usize, 40usize..360usize, b'a'..=b'z')
                    .prop_map(|(file, len, fill)| JournalModelStep::Create { file, len, fill }),
                (0usize..4usize, 40usize..360usize, b'a'..=b'z')
                    .prop_map(|(file, len, fill)| JournalModelStep::Modify { file, len, fill }),
                (0usize..4usize).prop_map(|file| JournalModelStep::Delete { file }),
                (0usize..4usize, 0usize..4usize).prop_map(|(src, dst)| JournalModelStep::Rename { src, dst }),
                Just(JournalModelStep::Mark),
                (0usize..16usize).prop_map(|numerator| JournalModelStep::Expire { numerator }),
                (0usize..16usize, prop::option::of(0usize..4usize), any::<bool>())
                    .prop_map(|(target_pick, path_pick, force)| JournalModelStep::Rollback { target_pick, path_pick, force }),
            ],
            4..=12,
        )
    ) {
        let dir = TestDir::new("journal-model");
        let root = dir.path().join("ws");
        fs::create_dir_all(&root).expect("mkdir ws");
        let canon_root = agyrs_core::paths::canonicalize_best_effort(&root);
        let mut session = Session::open_in(&dir.path().join("private/tx"), limit).expect("open");

        let names = ["f0.txt", "f1.txt", "f2.txt", "f3.txt"];
        let mut current_mem: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for (idx, name) in names.iter().enumerate() {
            if (seed_mask & (1 << idx)) != 0 {
                let bytes = vec![b'0' + idx as u8; 48];
                fs::write(root.join(name), &bytes).expect("seed");
                current_mem.insert((*name).to_string(), bytes);
            }
        }

        // Index by transaction id (`snapshots[id]` is exact workspace state right after tx `id`).
        let mut snapshots: Vec<BTreeMap<String, Vec<u8>>> = vec![current_mem.clone()];
        let mut model_labels: BTreeMap<String, u64> = BTreeMap::new();
        let scope = restore::RestoreScope {
            norm_root: &root,
            canon_root: &canon_root,
            allow_outside_cwd: false,
            extra_writable_dirs: &[],
        };
        let locks = LockConflicts::default();

        assert_journal_session_invariants(&session, &canon_root, &model_labels);

        for (step_idx, step) in steps.into_iter().enumerate() {
            match step {
                JournalModelStep::Create { file, len, fill } => {
                    let name = names[file % names.len()];
                    if current_mem.contains_key(name) {
                        continue;
                    }
                    let path = canon_root.join(name);
                    let new_bytes = vec![fill; len];
                    let mut p = PlannedWrite::new_write(path, name.into(), true);
                    p.new_bytes = new_bytes.clone();
                    crate::commit::transaction::commit_planned_writes(&[p.clone()], &locks)
                        .expect("commit create");
                    current_mem.insert(name.to_string(), new_bytes);
                    let id = session
                        .record(&canon_root, &[p], &[], &[])
                        .expect("model create record succeeds within limit");
                    snapshots.push(current_mem.clone());
                    assert_eq!(id as usize, snapshots.len() - 1);
                }
                JournalModelStep::Modify { file, len, fill } => {
                    let name = names[file % names.len()];
                    let Some(orig) = current_mem.get(name).cloned() else {
                        continue;
                    };
                    let path = canon_root.join(name);
                    let mut new_bytes = vec![fill; len];
                    if new_bytes == orig {
                        new_bytes.push(b'!');
                    }
                    let mut p = PlannedWrite::new_write(path, name.into(), false);
                    p.source = crate::types::DiskSnapshot::regular(orig, None);
                    p.new_bytes = new_bytes.clone();
                    crate::commit::transaction::commit_planned_writes(&[p.clone()], &locks)
                        .expect("commit modify");
                    current_mem.insert(name.to_string(), new_bytes);
                    let id = session
                        .record(&canon_root, &[p], &[], &[])
                        .expect("model modify record succeeds within limit");
                    snapshots.push(current_mem.clone());
                    assert_eq!(id as usize, snapshots.len() - 1);
                }
                JournalModelStep::Delete { file } => {
                    let name = names[file % names.len()];
                    let Some(orig) = current_mem.get(name).cloned() else {
                        continue;
                    };
                    let path = canon_root.join(name);
                    let mut p = PlannedWrite::new_delete(path, name.into());
                    p.source = crate::types::DiskSnapshot::regular(orig, None);
                    crate::commit::transaction::commit_planned_writes(&[p.clone()], &locks)
                        .expect("commit delete");
                    current_mem.remove(name);
                    let id = session
                        .record(&canon_root, &[p], &[], &[])
                        .expect("model delete record succeeds within limit");
                    snapshots.push(current_mem.clone());
                    assert_eq!(id as usize, snapshots.len() - 1);
                }
                JournalModelStep::Rename { src, dst } => {
                    let src_idx = src % names.len();
                    let dst_idx = dst % names.len();
                    if src_idx == dst_idx {
                        continue;
                    }
                    let src_name = names[src_idx];
                    let dst_name = names[dst_idx];
                    let Some(orig) = current_mem.get(src_name).cloned() else {
                        continue;
                    };
                    let src_path = canon_root.join(src_name);
                    let dst_path = canon_root.join(dst_name);
                    let dest_orig = current_mem.get(dst_name).cloned();
                    let dest_snap = match dest_orig {
                        Some(b) => crate::types::DiskSnapshot::regular(b, None),
                        None => crate::types::DiskSnapshot::Absent,
                    };
                    let mut p = PlannedWrite::new_move_rename(
                        src_path,
                        src_name.into(),
                        crate::types::MoveDestination::new(dst_path, dst_name.into(), dest_snap),
                    );
                    p.source = crate::types::DiskSnapshot::regular(orig.clone(), None);
                    p.new_bytes = orig.clone();
                    crate::commit::transaction::commit_planned_writes(&[p.clone()], &locks)
                        .expect("commit rename");
                    current_mem.remove(src_name);
                    current_mem.insert(dst_name.to_string(), orig);
                    let id = session
                        .record(&canon_root, &[p], &[], &[])
                        .expect("model rename record succeeds within limit");
                    snapshots.push(current_mem.clone());
                    assert_eq!(id as usize, snapshots.len() - 1);
                }
                JournalModelStep::Mark => {
                    let lbl = format!("m_{step_idx}");
                    let out = Request {
                        action: Action::Mark,
                        _cwd: None,
                        label: Some(lbl.clone()),
                        target: None,
                        paths: None,
                        dry_run: false,
                        force: false,
                        plan_rev: None,
                        session_id: None,
                    }
                    .execute(&mut session, scope, 8192, cfg(), &locks)
                    .expect("mark succeeds");
                    assert!(out.contains(&lbl));
                    let anchor = session
                        .records
                        .iter()
                        .rev()
                        .find(|r| r.root == canon_root)
                        .map_or(session.floor, |r| r.id.max(session.floor));
                    model_labels.insert(lbl, anchor);
                }
                JournalModelStep::Expire { numerator } => {
                    let id = if session.latest == 0 {
                        0
                    } else {
                        (numerator as u64) % (session.latest + 1)
                    };
                    session.expire_through(id);
                    assert!(session.floor >= id);
                }
                JournalModelStep::Rollback { target_pick, path_pick, force } => {
                    let mut candidate_targets: Vec<String> = vec!["last".into(), "initial".into()];
                    for id in 0..=session.latest {
                        candidate_targets.push(format!("t{id:03}"));
                    }
                    candidate_targets.extend(model_labels.keys().cloned());
                    let target = candidate_targets[target_pick % candidate_targets.len()].clone();
                    let paths = path_pick.map(|p| vec![names[p % names.len()].to_string()]);

                    let expected_target_id = session.resolve(&canon_root, &target);
                    let pre_latest = session.latest;
                    let rb_res = Request {
                        action: Action::Rollback,
                        _cwd: None,
                        label: None,
                        target: Some(target.clone()),
                        paths: paths.clone(),
                        dry_run: false,
                        force,
                        plan_rev: None,
                        session_id: None,
                    }
                    .execute(&mut session, scope, 8192, cfg(), &locks);

                    match expected_target_id {
                        Err(_) => {
                            proptest::prop_assert!(
                                rb_res.is_err(),
                                "rollback to unresolvable target {target} succeeded unexpectedly"
                            );
                            proptest::prop_assert_eq!(read_workspace_snapshot(&root), current_mem.clone());
                        }
                        Ok(target_id) => {
                            let expected_snap = &snapshots[target_id as usize];
                            match rb_res {
                                Ok(msg) => {
                                    let disk_now = read_workspace_snapshot(&root);
                                    if paths.is_none() {
                                        proptest::prop_assert_eq!(
                                            &disk_now,
                                            expected_snap,
                                            "full rollback to {} (id={}) did not match snapshot",
                                            target,
                                            target_id
                                        );
                                    } else if let Some(ref sel) = paths {
                                        for sel_name in sel {
                                            proptest::prop_assert_eq!(
                                                disk_now.get(sel_name),
                                                expected_snap.get(sel_name),
                                                "selective rollback path {} did not match snapshot",
                                                sel_name
                                            );
                                        }
                                    }
                                    current_mem = disk_now;
                                    if session.latest > pre_latest {
                                        // If rollback itself recorded a new tx, align snapshots vec.
                                        while (snapshots.len() as u64) <= session.latest {
                                            snapshots.push(current_mem.clone());
                                        }
                                    }
                                    let _ = msg;
                                }
                                Err(err) => {
                                    // Full rollback to a valid checkpoint inside the controlled workspace must succeed;
                                    // selective rollback legitimately rejects untouched paths.
                                    if paths.is_none() {
                                        proptest::prop_assert!(
                                            false,
                                            "full rollback to {} (id={}) failed unexpectedly: {}",
                                            target,
                                            target_id,
                                            err
                                        );
                                    }
                                    proptest::prop_assert_eq!(read_workspace_snapshot(&root), current_mem.clone());
                                }
                            }
                        }
                    }
                }
            }

            assert_eq!(read_workspace_snapshot(&root), current_mem);
            assert_journal_session_invariants(&session, &canon_root, &model_labels);
        }
    }
}

#[tokio::test]
async fn checkpoint_accepts_json_null_for_optional_booleans_and_strings() {
    let dir = TestDir::new("checkpoint-null-optionals");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let tx_dir = dir.path().join("private/tx");
    let _session = Session::open_in(&tx_dir, 64 * 1024).expect("open session");

    let req: Request = serde_json::from_value(json!({
        "action": "list",
        "cwd": null,
        "label": null,
        "target": null,
        "paths": null,
        "dry_run": null,
        "force": null
    }))
    .expect("null optionals must deserialize to defaults");
    assert!(!req.dry_run && !req.force);
    assert!(req.label.is_none() && req.target.is_none() && req.paths.is_none());

    let bad = serde_json::from_value::<Request>(json!({
        "action": "rollback",
        "target": "last",
        "dry_run": "true"
    }));
    assert!(bad.is_err(), "non-boolean string must still be rejected");
}

fn read_workspace_tree(root: &Path) -> (BTreeMap<String, Vec<u8>>, BTreeSet<String>) {
    fn walk(
        base: &Path,
        dir: &Path,
        files: &mut BTreeMap<String, Vec<u8>>,
        dirs: &mut BTreeSet<String>,
    ) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = agyrs_core::paths::rel_posix_under(base, &path).expect("rel path");
            let meta = fs::symlink_metadata(&path).expect("meta");
            if meta.is_dir() {
                dirs.insert(rel);
                walk(base, &path, files, dirs);
            } else {
                files.insert(rel, fs::read(&path).expect("read file"));
            }
        }
    }
    let mut files = BTreeMap::new();
    let mut dirs = BTreeSet::new();
    walk(root, root, &mut files, &mut dirs);
    (files, dirs)
}

fn expected_parent_dirs(files: &BTreeMap<String, Vec<u8>>) -> BTreeSet<String> {
    let mut dirs = BTreeSet::new();
    for rel in files.keys() {
        let mut cur = rel.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if parent.is_empty() {
                break;
            }
            dirs.insert(parent.to_string());
            cur = parent;
        }
    }
    dirs
}

fn tree_fold_key(rel: &str) -> String {
    rel.to_ascii_lowercase()
}

#[derive(Debug, Clone)]
enum DetachedNestedStep {
    Create { slot: usize, len: usize, fill: u8 },
    Modify { slot: usize, len: usize, fill: u8 },
    Delete { slot: usize },
    CaseFlip,
    Mark,
    Rollback { target_pick: usize },
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn checkpoint_execute_detached_matches_model_with_nested_dirs_and_case_renames(
        seed_mask in 0u8..16u8,
        steps in prop::collection::vec(
            prop_oneof![
                (0usize..4usize, 16usize..120usize, b'a'..=b'z')
                    .prop_map(|(slot, len, fill)| DetachedNestedStep::Create { slot, len, fill }),
                (0usize..4usize, 16usize..120usize, b'a'..=b'z')
                    .prop_map(|(slot, len, fill)| DetachedNestedStep::Modify { slot, len, fill }),
                (0usize..4usize).prop_map(|slot| DetachedNestedStep::Delete { slot }),
                Just(DetachedNestedStep::CaseFlip),
                Just(DetachedNestedStep::Mark),
                (0usize..16usize).prop_map(|target_pick| DetachedNestedStep::Rollback { target_pick }),
            ],
            4..=10,
        )
    ) {
        use std::sync::OnceLock;

        let local_session: Mutex<Option<super::Session>> = Mutex::new(None);

        static DETACHED_PROP_ENGINE: OnceLock<agyrs_core::workspace::WorkspaceEngine> =
            OnceLock::new();
        let engine = DETACHED_PROP_ENGINE.get_or_init(agyrs_core::workspace::WorkspaceEngine::new_default);
        let prop_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));

        let dir = TestDir::new("journal-detached-nested");
        let root = dir.path().join("ws");
        fs::create_dir_all(&root).expect("mkdir ws");
        let canon_root = agyrs_core::paths::canonicalize_best_effort(&root);
        let scope = restore::RestoreScope {
            norm_root: &root,
            canon_root: &canon_root,
            allow_outside_cwd: false,
            extra_writable_dirs: &[],
        };
        let locks = LockConflicts::default();

        let slots = [
            "top.txt",
            "sub/a.txt",
            "sub/deep/b.txt",
            "sub/Case.txt",
        ];
        let mut current_mem: BTreeMap<String, (String, Vec<u8>)> = BTreeMap::new();
        for (idx, rel) in slots.iter().enumerate() {
            if (seed_mask & (1 << idx)) != 0 {
                let p = root.join(rel);
                if let Some(parent) = p.parent() {
                    fs::create_dir_all(parent).expect("mkdir seed parent");
                }
                let bytes = vec![b'0' + idx as u8; 24];
                fs::write(&p, &bytes).expect("seed file");
                current_mem.insert(tree_fold_key(rel), ((*rel).to_string(), bytes));
            }
        }

        let to_flat = |m: &BTreeMap<String, (String, Vec<u8>)>| -> BTreeMap<String, Vec<u8>> {
            m.values().map(|(rel, b)| (rel.clone(), b.clone())).collect()
        };
        let initial_flat = to_flat(&current_mem);
        let mut model_dirs: BTreeSet<String> = expected_parent_dirs(&initial_flat);
        let mut snapshots: Vec<BTreeMap<String, Vec<u8>>> = vec![initial_flat];
        let mut dir_snapshots: Vec<BTreeSet<String>> = vec![model_dirs.clone()];
        let mut labels: Vec<String> = Vec::new();
        let mut next_tx: u64 = 0;

        for (step_idx, step) in steps.into_iter().enumerate() {
            match step {
                DetachedNestedStep::Create { slot, len, fill } => {
                    let rel = slots[slot % slots.len()];
                    let fk = tree_fold_key(rel);
                    if current_mem.contains_key(&fk) {
                        continue;
                    }
                    let path = canon_root.join(rel);
                    let bytes = vec![fill; len];
                    let mut p = PlannedWrite::new_write(path, rel.into(), true);
                    p.new_bytes = bytes.clone();
                    let rec = crate::commit::transaction::commit_planned_writes(
                        std::slice::from_ref(&p),
                        &locks,
                    )
                    .expect("commit nested create");
                    let recorded = Recorded::capture_in(
                        &local_session,
                        &[p],
                        &rec.created_dirs(),
                        &canon_root,
                        true,
                        false,
                    );
                    next_tx = recorded.id().expect("recorded create tx");
                    current_mem.insert(fk, (rel.to_string(), bytes));
                    let flat = to_flat(&current_mem);
                    model_dirs.extend(expected_parent_dirs(&flat));
                    snapshots.push(flat);
                    dir_snapshots.push(model_dirs.clone());
                    prop_assert_eq!(next_tx as usize, snapshots.len() - 1);
                }
                DetachedNestedStep::Modify { slot, len, fill } => {
                    let rel_default = slots[slot % slots.len()];
                    let fk = tree_fold_key(rel_default);
                    let Some((exact_rel, orig)) = current_mem.get(&fk).cloned() else {
                        continue;
                    };
                    let path = canon_root.join(&exact_rel);
                    let mut bytes = vec![fill; len];
                    if bytes == orig {
                        bytes.push(b'!');
                    }
                    let mut p = PlannedWrite::new_write(path, exact_rel.clone(), false);
                    p.source = crate::types::DiskSnapshot::regular(orig, None);
                    p.new_bytes = bytes.clone();
                    let rec = crate::commit::transaction::commit_planned_writes(
                        std::slice::from_ref(&p),
                        &locks,
                    )
                    .expect("commit nested modify");
                    let recorded = Recorded::capture_in(
                        &local_session,
                        &[p],
                        &rec.created_dirs(),
                        &canon_root,
                        true,
                        false,
                    );
                    next_tx = recorded.id().expect("recorded modify tx");
                    current_mem.insert(fk, (exact_rel, bytes));
                    snapshots.push(to_flat(&current_mem));
                    dir_snapshots.push(model_dirs.clone());
                    prop_assert_eq!(next_tx as usize, snapshots.len() - 1);
                }
                DetachedNestedStep::Delete { slot } => {
                    let rel_default = slots[slot % slots.len()];
                    let fk = tree_fold_key(rel_default);
                    let Some((exact_rel, orig)) = current_mem.get(&fk).cloned() else {
                        continue;
                    };
                    let path = canon_root.join(&exact_rel);
                    let mut p = PlannedWrite::new_delete(path, exact_rel);
                    p.source = crate::types::DiskSnapshot::regular(orig, None);
                    let rec = crate::commit::transaction::commit_planned_writes(
                        std::slice::from_ref(&p),
                        &locks,
                    )
                    .expect("commit nested delete");
                    let recorded = Recorded::capture_in(
                        &local_session,
                        &[p],
                        &rec.created_dirs(),
                        &canon_root,
                        true,
                        false,
                    );
                    next_tx = recorded.id().expect("recorded delete tx");
                    current_mem.remove(&fk);
                    snapshots.push(to_flat(&current_mem));
                    dir_snapshots.push(model_dirs.clone());
                    prop_assert_eq!(next_tx as usize, snapshots.len() - 1);
                }
                DetachedNestedStep::CaseFlip => {
                    let fk = tree_fold_key("sub/Case.txt");
                    let Some((exact_rel, orig)) = current_mem.get(&fk).cloned() else {
                        continue;
                    };
                    let new_rel = if exact_rel == "sub/Case.txt" {
                        "sub/case.txt"
                    } else {
                        "sub/Case.txt"
                    };
                    let src_path = canon_root.join(&exact_rel);
                    let dst_path = canon_root.join(new_rel);
                    let mut p = PlannedWrite::new_case_rename(
                        src_path,
                        exact_rel,
                        dst_path,
                        new_rel.to_string(),
                    );
                    p.source = crate::types::DiskSnapshot::regular(
                        orig.clone(),
                        Some(crate::plan::planner::cas_meta_from_fs(
                            &fs::metadata(canon_root.join(if new_rel == "sub/case.txt" {
                                "sub/Case.txt"
                            } else {
                                "sub/case.txt"
                            }))
                            .expect("case flip meta"),
                        )),
                    );
                    p.new_bytes = orig.clone();
                    let rec = crate::commit::transaction::commit_planned_writes(
                        std::slice::from_ref(&p),
                        &locks,
                    )
                    .expect("commit nested case flip");
                    let recorded = Recorded::capture_in(
                        &local_session,
                        &[p],
                        &rec.created_dirs(),
                        &canon_root,
                        true,
                        false,
                    );
                    next_tx = recorded.id().expect("recorded case flip tx");
                    current_mem.insert(fk, (new_rel.to_string(), orig));
                    snapshots.push(to_flat(&current_mem));
                    dir_snapshots.push(model_dirs.clone());
                    prop_assert_eq!(next_tx as usize, snapshots.len() - 1);
                }
                DetachedNestedStep::Mark => {
                    let lbl = format!("m_{step_idx}");
                    let msg = Request {
                        action: Action::Mark,
                        _cwd: None,
                        label: Some(lbl.clone()),
                        target: None,
                        paths: None,
                        dry_run: false,
                        force: false,
                        plan_rev: None,
                        session_id: None,
                    }
                    .execute_detached_in(&local_session, scope, 8192, prop_cfg, &locks)
                    .expect("detached mark succeeds");
                    prop_assert!(msg.contains(&lbl));
                    labels.push(lbl);
                }
                DetachedNestedStep::Rollback { target_pick } => {
                    let mut targets: Vec<String> = vec!["last".into(), "initial".into()];
                    for id in 0..=next_tx {
                        targets.push(format!("t{id:03}"));
                    }
                    targets.extend(labels.iter().cloned());
                    let target = targets[target_pick % targets.len()].clone();

                    let resolved_id =
                        with_session_in(&local_session, Some(&canon_root), |s| s.resolve(&canon_root, &target));
                    let rb_res = Request {
                        action: Action::Rollback,
                        _cwd: None,
                        label: None,
                        target: Some(target.clone()),
                        paths: None,
                        dry_run: false,
                        force: false,
                        plan_rev: None,
                        session_id: None,
                    }
                    .execute_detached_in(&local_session, scope, 8192, prop_cfg, &locks);

                    match resolved_id {
                        Err(_) => {
                            prop_assert!(rb_res.is_err());
                        }
                        Ok(target_id) => {
                            let expected = &snapshots[target_id as usize];
                            let expected_dirs = &dir_snapshots[target_id as usize];
                            let _msg = rb_res.unwrap_or_else(|e| {
                                panic!("execute_detached rollback to {target} (id={target_id}) failed: {e}")
                            });
                            let (disk_files, disk_dirs) = read_workspace_tree(&root);
                            prop_assert_eq!(&disk_files, expected, "target={}", target);
                            prop_assert_eq!(
                                &disk_dirs,
                                expected_dirs,
                                "directory mismatch after rollback to {}",
                                target
                            );
                            current_mem = expected
                                .iter()
                                .map(|(rel, b)| (tree_fold_key(rel), (rel.clone(), b.clone())))
                                .collect();
                            model_dirs = expected_dirs.clone();
                            let latest_now =
                                with_session_in(&local_session, Some(&canon_root), |s| Ok(s.latest))
                                    .expect("read latest");
                            while (snapshots.len() as u64) <= latest_now {
                                snapshots.push(to_flat(&current_mem));
                                dir_snapshots.push(model_dirs.clone());
                            }
                            next_tx = latest_now;
                        }
                    }
                }
            }

            let expected_now = to_flat(&current_mem);
            let (disk_files, disk_dirs) = read_workspace_tree(&root);
            prop_assert_eq!(&disk_files, &expected_now);
            prop_assert_eq!(&disk_dirs, &model_dirs);
        }
    }
}

#[tokio::test]
async fn checkpoint_mark_skips_pending_tx_and_discard_leaves_no_dangling_label() {
    use crate::{
        EditServices, VerifyRequest, VerifyResult, VerifyRunner, run_apply_edits_with_services,
    };
    use agyrs_core::process::ExecOutput;
    use agyrs_verify::prepare_executed_verify;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    // 1. Unit check: `mark_label_in_session` skips pending transactions, `remove_record` prunes
    //    labels pointing to discarded transactions, while `store()` eviction keeps floor labels.
    let dir = TestDir::new("checkpoint-pending-discard");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let (_, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let mut session = Session::open_in(&dir.path().join("private/tx"), 64 * 1024).expect("open");

    let mk_create = |name: &str, bytes: &[u8]| {
        let mut p = PlannedWrite::new_write(canon_ws.join(name), name.to_string(), false);
        p.new_bytes = bytes.to_vec();
        p
    };

    let t1 = session
        .record(&canon_ws, &[mk_create("a.txt", b"aaa")], &[], &[])
        .expect("record t1");
    let t2 = session
        .record(&canon_ws, &[mk_create("b.txt", b"bbb")], &[], &[])
        .expect("record t2");
    session.pending.lock().insert(t2);

    let skipped_msg =
        mark_label_in_session(&mut session, &canon_ws, Some("while_t2_pending".into()))
            .expect("mark skips pending t2");
    assert!(skipped_msg.starts_with(&format!("Marked while_t2_pending at t{t1:03} ")));
    assert!(skipped_msg.contains("inventory=unavailable (pending transaction)"));
    assert_eq!(session.resolve(&canon_ws, "while_t2_pending"), Ok(t1));

    // When all transactions for this workspace are pending, mark falls back to `floor` (t000).
    session.pending.lock().insert(t1);
    let floor_msg = mark_label_in_session(&mut session, &canon_ws, Some("all_pending".into()))
        .expect("mark falls back to floor when all tx pending");
    assert!(floor_msg.starts_with("Marked all_pending at t000 "));
    assert_eq!(session.resolve(&canon_ws, "all_pending"), Ok(0));
    session.pending.lock().remove(&t1);

    // Discarding `t2` via `remove_record` must remove any label pointing to `t2` without disturbing earlier labels.
    session
        .labels
        .insert((canon_ws.clone(), "dangling_t2".into()), t2);
    session.remove_record(t2);
    assert!(!session.records.iter().any(|r| r.id == t2));
    assert!(!session.pending.lock().contains(&t2));
    assert!(
        !session
            .labels
            .contains_key(&(canon_ws.clone(), "dangling_t2".into()))
    );
    assert!(session.resolve(&canon_ws, "dangling_t2").is_err());
    assert!(!session.list(&canon_ws).contains("dangling_t2"));
    assert_eq!(session.resolve(&canon_ws, "while_t2_pending"), Ok(t1));

    // Quota eviction promoting `t1` to `floor` must continue to preserve floor labels.
    let mut evict_session =
        Session::open_in(&dir.path().join("private/evict"), 2_000).expect("open evict");
    let e1 = evict_session
        .record(&canon_ws, &[mk_create("e1.bin", &[b'1'; 900])], &[], &[])
        .expect("record e1");
    evict_session
        .labels
        .insert((canon_ws.clone(), "floor_lbl".into()), e1);
    let _e2 = evict_session
        .record(&canon_ws, &[mk_create("e2.bin", &[b'2'; 900])], &[], &[])
        .expect("record e2 evicts e1 to floor");
    assert_eq!(evict_session.floor, e1);
    assert_eq!(evict_session.resolve(&canon_ws, "floor_lbl"), Ok(e1));

    // 2. End-to-end: marking during an in-flight `rollback_on_verify_fail: true` verify skips
    //    the pending tx and leaves a valid label after verify failure discards the pending tx.
    let e2e_ws = dir.path().join("e2e_ws");
    fs::create_dir_all(&e2e_ws).expect("mkdir e2e_ws");
    let target = e2e_ws.join("f.txt");
    fs::write(&target, "v0\n").expect("seed f.txt");
    let tx1_out = apply(
        &e2e_ws,
        json!([{ "path": "f.txt", "hunks": [{ "target": "v0", "replacement": "v1" }] }]),
    )
    .await;
    let tx1_id = tx1_out
        .split("[tx: ")
        .nth(1)
        .expect("tx badge")
        .split(']')
        .next()
        .expect("tx id")
        .to_string();

    struct MarkDuringVerifyRunner {
        ws_root: PathBuf,
        mark_out: Arc<Mutex<Option<agyrs_core::ToolOutput>>>,
    }
    impl VerifyRunner for MarkDuringVerifyRunner {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            let ws_root = self.ws_root.clone();
            let mark_out = Arc::clone(&self.mark_out);
            Box::pin(async move {
                let out = run_checkpoint(
                    json!({ "action": "mark", "label": "during_verify" }),
                    &ws_root,
                    cfg(),
                )
                .await;
                *mark_out.lock() = Some(out);
                VerifyResult {
                    executed: prepare_executed_verify(
                        request.command,
                        ExecOutput {
                            exit_code: Some(1),
                            stdout: String::new(),
                            stderr: "boom".into(),
                            timed_out: false,
                            error: None,
                        },
                        5,
                        request.max_bytes,
                    ),
                    job_id: None,
                    log_id: None,
                    pending_log: None,
                    capture_truncated: false,
                }
            })
        }
    }

    let mark_out = Arc::new(Mutex::new(None));
    let runner = MarkDuringVerifyRunner {
        ws_root: e2e_ws.clone(),
        mark_out: Arc::clone(&mark_out),
    };
    let failed = run_apply_edits_with_services(
        json!({
            "edits": [{ "path": "f.txt", "hunks": [{ "target": "v1", "replacement": "v2" }] }],
            "verify": "fail",
            "rollback_on_verify_fail": true
        }),
        &e2e_ws,
        cfg(),
        None,
        EditServices {
            verify_runner: Some(&runner),
            ..Default::default()
        },
    )
    .await;
    assert!(failed.is_error, "expected verify rollback failure");
    assert_eq!(fs::read_to_string(&target).expect("rolled back"), "v1\n");

    let mark_res = mark_out.lock().take().expect("mark output");
    assert!(!mark_res.is_error, "{}", mark_res.text);
    assert!(
        mark_res
            .text
            .starts_with(&format!("Marked during_verify at {tx1_id} ")),
        "mark during pending verify must skip the pending tx"
    );

    let listed = checkpoint(&e2e_ws, json!({ "action": "list" })).await;
    assert!(
        listed.contains(&format!("during_verify -> {tx1_id}")),
        "{listed}"
    );
    let diff = checkpoint(
        &e2e_ws,
        json!({ "action": "diff", "target": "during_verify" }),
    )
    .await;
    assert!(
        diff.contains(&format!("No changes since {tx1_id}")),
        "{diff}"
    );
}

fn cleanup_persistent_test_scope(canon_ws: &Path, session_id: Option<&str>) {
    let dir_to_remove = registry::with_session_for_scope(canon_ws, session_id, |s| {
        Ok(s.persistent.then(|| s.dir.clone()))
    })
    .ok()
    .flatten();
    evict_scope_from_registry(canon_ws, session_id);
    if let Some(dir) = dir_to_remove {
        let _ = fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn nested_edits_bind_validated_targets_and_keep_relative_read_only_policy() {
    let dir = TestDir::new("nested-scope");
    let root = dir.path();
    let child = root.join("repo");
    fs::create_dir_all(child.join("protected")).unwrap();
    let nested = canonicalize_best_effort(&child);
    let sessions = crate::WorkspaceSessions::default();
    sessions.register_workspace_session(root, "parent-a");
    sessions.register_workspace_session(root, "parent-b");
    sessions.register_workspace_session(&child, "child");
    let services = crate::EditServices {
        checkpoint_roots: std::slice::from_ref(&child),
        sessions: Some(&sessions),
        extra_read_only_dirs: &[PathBuf::from("protected")],
        ..Default::default()
    };
    let apply = |args| crate::run_apply_edits_with_services(args, root, cfg(), None, services);
    let blocked = apply(json!({"session_id":"child", "edits":[
        {"path":"repo/protected/x", "create":"closed"},
        {"path":"other.txt", "create":"must remain atomic"}
    ]}))
    .await;
    assert!(
        blocked.is_error && blocked.text.contains("read-only"),
        "{}",
        blocked.text
    );
    assert!(!root.join("other.txt").exists());
    let edit = json!({"edits":[{"path":"repo/file.txt", "create":"v1"}]});
    let receipt = registry::scope_receipt(&nested, "child");
    let mut preview = edit.clone();
    preview["dry_run"] = json!(true);
    let dry = apply(preview).await;
    assert!(!dry.is_error && dry.text.contains(&receipt), "{}", dry.text);
    assert!(!child.join("file.txt").exists());
    let committed = apply(edit).await;
    assert!(
        !committed.is_error && committed.text.contains(&receipt),
        "{}",
        committed.text
    );
    let list = checkpoint(&child, json!({"action":"list","session_id":"child"})).await;
    assert!(list.contains("file.txt") && list.contains("t001"), "{list}");
    let parent = checkpoint(root, json!({"action":"list","session_id":"parent-a"})).await;
    assert!(!parent.contains("file.txt"), "{parent}");
    for dry_run in [true, false] {
        let restored = checkpoint(
            &child,
            json!({"action":"rollback", "target":"last", "dry_run":dry_run, "session_id":"child"}),
        )
        .await;
        assert!(restored.contains(&receipt), "{restored}");
        assert_eq!(child.join("file.txt").exists(), dry_run);
    }
}

#[tokio::test]
async fn workspace_and_session_id_isolate_checkpoints_without_env_mutation() {
    let ws_a_dir = TestDir::new("iso-ws-a");
    let ws_b_dir = TestDir::new("iso-ws-b");
    let (_, canon_a) = crate::commit::fs_ops::anchor_workspace_boundary(ws_a_dir.path());
    let (_, canon_b) = crate::commit::fs_ops::anchor_workspace_boundary(ws_b_dir.path());

    let file_a = ws_a_dir.path().join("a.txt");
    let file_b = ws_b_dir.path().join("b.txt");
    fs::write(&file_a, "v0\n").expect("seed a.txt");
    fs::write(&file_b, "b0\n").expect("seed b.txt");

    let out_a1 = crate::run_apply_edits(
        json!({
            "session_id": "sess-1",
            "edits": [{ "path": "a.txt", "target": "v0", "replacement": "v1" }]
        }),
        ws_a_dir.path(),
        cfg(),
    )
    .await;
    assert!(!out_a1.is_error, "{}", out_a1.text);

    let out_a2 = crate::run_apply_edits(
        json!({
            "session_id": "sess-2",
            "edits": [{ "path": "a.txt", "target": "v1", "replacement": "v2" }]
        }),
        ws_a_dir.path(),
        cfg(),
    )
    .await;
    assert!(!out_a2.is_error, "{}", out_a2.text);

    let out_b1 = crate::run_apply_edits(
        json!({
            "session_id": "sess-1",
            "edits": [{ "path": "b.txt", "target": "b0", "replacement": "b1" }]
        }),
        ws_b_dir.path(),
        cfg(),
    )
    .await;
    assert!(!out_b1.is_error, "{}", out_b1.text);

    let list_a1 = checkpoint(
        ws_a_dir.path(),
        json!({ "action": "list", "session_id": "sess-1" }),
    )
    .await;
    let list_a2 = checkpoint(
        ws_a_dir.path(),
        json!({ "action": "list", "session_id": "sess-2" }),
    )
    .await;
    let list_b1 = checkpoint(
        ws_b_dir.path(),
        json!({ "action": "list", "session_id": "sess-1" }),
    )
    .await;
    assert!(
        list_a1.contains("a.txt") && !list_a1.contains("b.txt"),
        "{list_a1}"
    );
    assert!(
        list_a2.contains("a.txt") && !list_a2.contains("b.txt"),
        "{list_a2}"
    );
    assert!(
        list_b1.contains("b.txt") && !list_b1.contains("a.txt"),
        "{list_b1}"
    );

    // Rollback sess-2 only reverts v2 -> v1, leaving b.txt in ws_b untouched.
    let rb_a2 = checkpoint(
        ws_a_dir.path(),
        json!({ "action": "rollback", "target": "last", "session_id": "sess-2" }),
    )
    .await;
    assert!(rb_a2.contains("Rolled back"), "{rb_a2}");
    assert_eq!(fs::read_to_string(&file_a).expect("read a.txt"), "v1\n");
    assert_eq!(fs::read_to_string(&file_b).expect("read b.txt"), "b1\n");

    // register_workspace_session routes requests without explicit session_id.
    register_workspace_session(ws_a_dir.path(), "registered-sess");
    let out_reg = crate::run_apply_edits(
        json!({
            "edits": [{ "path": "a.txt", "target": "v1", "replacement": "v3" }]
        }),
        ws_a_dir.path(),
        cfg(),
    )
    .await;
    assert!(!out_reg.is_error, "{}", out_reg.text);
    let list_reg = checkpoint(
        ws_a_dir.path(),
        json!({ "action": "list", "session_id": "registered-sess" }),
    )
    .await;
    assert!(
        list_reg.contains("t001") && list_reg.contains("a.txt"),
        "{list_reg}"
    );
    register_workspace_session(ws_a_dir.path(), "");

    cleanup_persistent_test_scope(&canon_a, Some("sess-1"));
    cleanup_persistent_test_scope(&canon_a, Some("sess-2"));
    cleanup_persistent_test_scope(&canon_a, Some("registered-sess"));
    cleanup_persistent_test_scope(&canon_b, Some("sess-1"));
}

#[tokio::test]
async fn quota_eviction_preserves_same_session_label_in_other_workspace() {
    let a = TestDir::new("quota-a");
    let b = TestDir::new("quota-b");
    let (_, canon_a) = crate::commit::fs_ops::anchor_workspace_boundary(a.path());
    let (_, canon_b) = crate::commit::fs_ops::anchor_workspace_boundary(b.path());
    let sid = "shared-quota-test";
    let original = "a".repeat(4096);
    for root in [a.path(), b.path()] {
        fs::write(root.join("data.txt"), &original).unwrap();
        checkpoint(
            root,
            json!({"action":"mark", "label":"base", "session_id":sid}),
        )
        .await;
    }
    registry::with_session_for_scope(&canon_a, Some(sid), |s| {
        assert_eq!(s.resolve(&canon_a, "base"), Ok(0));
        s.limit = 10 * 1024;
        Ok(())
    })
    .unwrap();
    let first = "b".repeat(4096);
    let second = "c".repeat(4096);
    for (root, before, after, tx) in [
        (b.path(), &original, &first, "t001"),
        (a.path(), &original, &first, "t001"),
        (a.path(), &first, &second, "t002"),
    ] {
        let out = crate::run_apply_edits(
            json!({"session_id":sid, "edits":[{
                "path":"data.txt", "target":before, "replacement":after
            }]}),
            root,
            cfg(),
        )
        .await;
        assert!(!out.is_error && out.text.contains(tx), "{}", out.text);
    }
    registry::with_session_for_scope(&canon_a, Some(sid), |s| {
        assert_eq!(s.floor, 1);
        assert!(s.resolve(&canon_a, "base").is_err());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        fs::read_to_string(b.path().join("data.txt")).unwrap(),
        first
    );
    if registry::with_session_for_scope(&canon_b, Some(sid), |s| Ok(s.persistent)).unwrap() {
        evict_scope_from_registry(&canon_b, Some(sid));
    }
    let rollback = checkpoint(
        b.path(),
        json!({"action":"rollback", "target":"base", "session_id":sid}),
    )
    .await;
    assert!(rollback.contains("Rolled back"), "{rollback}");
    assert_eq!(
        fs::read_to_string(b.path().join("data.txt")).unwrap(),
        original
    );
    assert_eq!(
        fs::read_to_string(a.path().join("data.txt")).unwrap(),
        second
    );
    cleanup_persistent_test_scope(&canon_a, Some(sid));
    cleanup_persistent_test_scope(&canon_b, Some(sid));
}

#[test]
fn ttl_sweep_protects_reopened_session_between_transactions() {
    use std::time::Duration;

    if !isolated_plugin_data::in_child() {
        return;
    }
    let dir = TestDir::new("ttl-reopen");
    let root = dir.path().join("checkpoints");
    let session = root.join("0123456789abcdef").join("fedcba9876543210");
    let ws = dir.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let open = || Session::open_persistent_in(&session, &ws, 64 * 1024).unwrap();
    let sweep =
        || storage::sweep_expired_checkpoints_with_ttl(&root, Duration::from_secs(60), None);
    let expire = || {
        let path = session.join("meta.json");
        let mut meta: storage::SessionMeta =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        meta.updated_at_ms = 0;
        fs::write(path, serde_json::to_vec(&meta).unwrap()).unwrap();
    };
    let mut plan = PlannedWrite::new_write(ws.join("data"), "data".into(), false);
    plan.new_bytes = b"first".to_vec();
    open()
        .record(&ws, std::slice::from_ref(&plan), &[], &[])
        .unwrap();
    expire();
    let first = open();
    let mut second = open();
    drop(first);
    sweep();
    assert!(session.join("t001.json").exists(), "swept a live session");
    {
        let _tx = second.acquire_tx_lock().unwrap();
        plan.new_bytes = b"second".to_vec();
        assert_eq!(second.record(&ws, &[plan], &[], &[]).unwrap(), 2);
    }
    drop(second);
    assert_eq!(open().records.len(), 2);
    expire();
    sweep();
    assert!(!session.exists(), "last close must allow expiry");
    assert!(open().records.is_empty());
}

#[test]
fn checkpoint_metadata_failure_preserves_history_and_does_not_publish_failed_marks() {
    let dir = TestDir::new("checkpoint-meta-failure");
    let ws = dir.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let store = dir.path().join("ckpt/ws/session");
    let open = || Session::open_persistent_in(&store, &ws, 64 * 1024).unwrap();
    let mut writer = open();
    let mut plan = PlannedWrite::new_write(ws.join("data"), "data".into(), false);
    plan.new_bytes = b"first".to_vec();
    writer
        .record(&ws, std::slice::from_ref(&plan), &[], &[])
        .unwrap();
    let labels = ["saved", "second-mark", "third-mark", "fourth-mark"];
    for label in labels {
        let receipt = actions::mark_with_proof(
            &mut writer,
            &ws,
            Some(label.into()),
            label.as_bytes().to_vec(),
        )
        .unwrap();
        assert!(receipt.contains("inventory=stored"), "{receipt}");
    }
    let mut peer = open();
    assert!(!peer.persistent_changed_locked().unwrap());
    let meta = store.join("meta.json");
    let original = store.join("saved-meta.json");
    fs::rename(&meta, &original).unwrap();
    fs::create_dir(&meta).unwrap();
    assert!(
        actions::mark_with_proof(
            &mut writer,
            &ws,
            Some("retry".into()),
            b"staged inventory".to_vec(),
        )
        .is_err()
    );
    assert!(writer.resolve(&ws, "retry").is_err());
    plan.new_bytes = b"second".to_vec();
    assert_eq!(writer.record(&ws, &[plan], &[], &[]).unwrap(), 2);
    assert_eq!(writer.resolve(&ws, "saved"), Ok(1));
    fs::remove_dir(&meta).unwrap();
    fs::rename(&original, &meta).unwrap();
    assert!(
        peer.persistent_changed_locked().unwrap(),
        "unchanged metadata hides a new durable transaction"
    );
    peer.sync_persistent_locked().unwrap();
    assert_eq!(peer.records.len(), 2);
    assert_eq!(peer.resolve(&ws, "saved"), Ok(1));
    assert!(peer.resolve(&ws, "retry").is_err());
    let reopened = open();
    for label in labels {
        assert_eq!(reopened.load_proof(label, 1).unwrap().1, label.as_bytes());
    }
    writer.sync_persistent_locked().unwrap();
    mark_label_in_session(&mut writer, &ws, Some("retry".into())).unwrap();
    assert_eq!(open().resolve(&ws, "retry"), Ok(2));
}

#[tokio::test]
async fn persistent_checkpoint_reopens_without_long_lock_recovers_corrupt_blob_and_sweeps_ttl() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    let dir = TestDir::new("persistent-ckpt");
    let ws = dir.path().join("ws");
    let ckpt_root = dir.path().join("ckpt");
    let ckpt_dir = ckpt_root.join("0123456789abcdef").join("fedcba9876543210");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let (norm_ws, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let target = canon_ws.join("f.txt");
    fs::write(&target, b"v0\n").expect("seed f.txt");

    let scope = restore::RestoreScope {
        norm_root: &norm_ws,
        canon_root: &canon_ws,
        allow_outside_cwd: false,
        extra_writable_dirs: &[],
    };

    // 1. Record t001, t002, t003 and label "after_t1" in persistent session s1, then drop s1.
    let broken_hash = {
        let mut s1 =
            Session::open_persistent_in(&ckpt_dir, &canon_ws, 256 * 1024).expect("open s1");
        assert!(
            !ckpt_dir.join("owner.lock").exists(),
            "persistent session must not create exclusive owner.lock"
        );
        let mut p1 = PlannedWrite::new_write(target.clone(), "f.txt".into(), false);
        p1.source = crate::types::DiskSnapshot::regular(b"v0\n".to_vec(), None);
        p1.new_bytes = b"v1\n".to_vec();
        fs::write(&target, b"v1\n").expect("write v1");
        assert_eq!(s1.record(&canon_ws, &[p1], &[], &[]).expect("t1"), 1);

        Request {
            action: Action::Mark,
            _cwd: None,
            label: Some("after_t1".into()),
            target: None,
            paths: None,
            dry_run: false,
            force: false,
            plan_rev: None,
            session_id: None,
        }
        .execute(&mut s1, scope, 8192, cfg(), &LockConflicts::default())
        .expect("mark");

        let mut p2 = PlannedWrite::new_write(target.clone(), "f.txt".into(), false);
        p2.source = crate::types::DiskSnapshot::regular(b"v1\n".to_vec(), None);
        p2.new_bytes = b"v2\n".to_vec();
        fs::write(&target, b"v2\n").expect("write v2");
        assert_eq!(s1.record(&canon_ws, &[p2], &[], &[]).expect("t2"), 2);

        let mut p3 = PlannedWrite::new_write(target.clone(), "f.txt".into(), false);
        p3.source = crate::types::DiskSnapshot::regular(b"v2\n".to_vec(), None);
        p3.new_bytes = b"v3\n".to_vec();
        fs::write(&target, b"v3\n").expect("write v3");
        assert_eq!(s1.record(&canon_ws, &[p3], &[], &[]).expect("t3"), 3);

        // Concurrent reopen while s1 is still live must NOT block on any long lock.
        let s_concurrent =
            Session::open_persistent_in(&ckpt_dir, &canon_ws, 256 * 1024).expect("concurrent");
        assert_eq!(s_concurrent.latest, 3);
        assert_eq!(s_concurrent.records.len(), 3);
        assert_eq!(s_concurrent.resolve(&canon_ws, "after_t1"), Ok(1));

        digest(b"v1\n").expect("hash v1")
    };

    // 2. Reopen s2 from disk and verify full history & label survive.
    let s2 = Session::open_persistent_in(&ckpt_dir, &canon_ws, 256 * 1024).expect("reopen s2");
    assert_eq!(s2.latest, 3);
    assert_eq!(s2.floor, 0);
    assert_eq!(s2.resolve(&canon_ws, "after_t1"), Ok(1));
    drop(s2);

    // 3. Corrupt/delete v1 blob (referenced by t001 and t002) -> reopen must advance floor >= 2
    //    and preserve t003 so rollback to t002 restores v2 without crossing broken t002.
    fs::remove_file(ckpt_dir.join(&broken_hash)).expect("remove broken blob");
    let mut s3 = Session::open_persistent_in(&ckpt_dir, &canon_ws, 256 * 1024).expect("reopen s3");
    assert!(s3.floor >= 2, "expected safe floor >= 2, got {}", s3.floor);
    assert_eq!(s3.records.len(), 1, "only t003 should survive");
    assert_eq!(s3.records[0].id, 3);
    let rb = Request {
        action: Action::Rollback,
        _cwd: None,
        label: None,
        target: Some("last".into()),
        paths: None,
        dry_run: false,
        force: false,
        plan_rev: None,
        session_id: None,
    }
    .execute(&mut s3, scope, 8192, cfg(), &LockConflicts::default())
    .expect("rollback t003");
    assert!(rb.contains("Rolled back"), "{rb}");
    assert_eq!(fs::read(&target).expect("read v2"), b"v2\n");
    drop(s3);

    // 4. TTL sweep cleans expired scope dir (>7 days) while preserving fresh dir.
    let stale_dir = ckpt_root.join("0123456789abcdef").join("1111111111111111");
    fs::create_dir_all(&stale_dir).expect("mkdir stale");
    let stale_meta = storage::SessionMeta {
        proofs: Vec::new(),
        version: 1,
        latest: 1,
        floor: 0,
        labels: BTreeMap::new(),
        discarded: Default::default(),
        updated_at_ms: now_ms().saturating_sub(8 * 24 * 60 * 60 * 1000),
    };
    fs::write(
        stale_dir.join("meta.json"),
        serde_json::to_vec(&stale_meta).expect("serialize stale meta"),
    )
    .expect("write stale meta");
    storage::sweep_expired_checkpoints_with_ttl(
        &ckpt_root,
        std::time::Duration::from_secs(7 * 24 * 60 * 60),
        Some(&ckpt_dir),
    );
    assert!(!stale_dir.exists(), "expired session dir must be swept");
    assert!(ckpt_dir.exists(), "active session dir must be preserved");

    // 5. E2E reload simulation: apply -> evict from SESSIONS -> checkpoint rollback recovers from disk.
    let e2e_ws_dir = TestDir::new("persistent-e2e-reload");
    let (_, canon_e2e) = crate::commit::fs_ops::anchor_workspace_boundary(e2e_ws_dir.path());
    let e2e_file = e2e_ws_dir.path().join("doc.txt");
    fs::write(&e2e_file, "before-reload\n").expect("seed doc.txt");
    let out = crate::run_apply_edits(
        json!({
            "session_id": "reload-sess",
            "edits": [{ "path": "doc.txt", "target": "before-reload", "replacement": "after-reload" }]
        }),
        e2e_ws_dir.path(),
        cfg(),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        !crate::has_ephemeral_checkpoints()
            || registry::with_session_for_scope(&canon_e2e, Some("reload-sess"), |s| Ok(
                s.persistent
            ))
            .unwrap_or(false),
        "persistent scope expected when plugin data dir resolves"
    );
    evict_scope_from_registry(&canon_e2e, Some("reload-sess"));
    let rb_e2e = checkpoint(
        e2e_ws_dir.path(),
        json!({ "action": "rollback", "target": "last", "session_id": "reload-sess" }),
    )
    .await;
    assert!(rb_e2e.contains("Rolled back"), "{rb_e2e}");
    assert_eq!(
        fs::read_to_string(&e2e_file).expect("read restored doc"),
        "before-reload\n"
    );
    cleanup_persistent_test_scope(&canon_e2e, Some("reload-sess"));
}

#[tokio::test]
async fn external_before_after_snapshot_and_read_only_check_roundtrip_rollback() {
    let dir = TestDir::new("external-hook-ckpt");
    let ws = dir.path();
    let (_, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(ws);
    let ro_dir = ws.join("locked");
    fs::create_dir_all(&ro_dir).expect("mkdir locked");
    let existing = ws.join("ext.txt");
    let created = ws.join("new_ext.txt");
    fs::write(&existing, "ext-orig\n").expect("seed ext.txt");

    // 1. Read-only checks block `.git` internals and extra_read_only_dirs.
    let git_err = check_read_only_path(ws, &ws.join(".git").join("config"), &[])
        .expect_err(".git must be rejected");
    assert!(git_err.contains(".git"), "{git_err}");
    let ro_err = check_read_only_path(ws, &ro_dir.join("file.txt"), std::slice::from_ref(&ro_dir))
        .expect_err("read-only dir must be rejected");
    assert!(ro_err.contains("read-only"), "{ro_err}");
    check_read_only_path(ws, &existing, &[ro_dir]).expect("normal file allowed");

    // 2. Capture before -> external write -> commit after for existing file and brand-new file.
    let sid = Some("hook-sess");
    let snap1 = capture_external_before_blob(ws, sid, &existing).expect("capture existing");
    assert!(snap1.existed && !snap1.is_dir && snap1.blob_hash.is_some());
    fs::write(&existing, "ext-modified\n").expect("external modify");
    let tx1 = commit_external_after_snapshot(ws, sid, &existing, snap1).expect("commit existing");
    assert_eq!(tx1, 1);

    let snap2 = capture_external_before_blob(ws, sid, &created).expect("capture absent");
    assert!(!snap2.existed && snap2.blob_hash.is_none());
    fs::write(&created, "ext-created\n").expect("external create");
    let tx2 = commit_external_after_snapshot(ws, sid, &created, snap2).expect("commit created");
    assert_eq!(tx2, 2);

    // 3. Checkpoint list & rollback restores existing file and removes newly created file.
    let list = checkpoint(ws, json!({ "action": "list", "session_id": "hook-sess" })).await;
    assert!(list.contains("t001") && list.contains("t002"), "{list}");
    let rb = checkpoint(
        ws,
        json!({ "action": "rollback", "target": "t000", "session_id": "hook-sess" }),
    )
    .await;
    assert!(rb.contains("Rolled back"), "{rb}");
    assert_eq!(
        fs::read_to_string(&existing).expect("read ext.txt"),
        "ext-orig\n"
    );
    assert!(
        !created.exists(),
        "externally created file must be deleted on rollback"
    );

    cleanup_persistent_test_scope(&canon_ws, sid);
}

#[test]
fn external_commit_retains_pre_blob_when_evicting_sole_previous_holder() {
    let dir = TestDir::new("ext-evict-preblob");
    let ws = dir.path().join("ws");
    let ckpt_dir = dir.path().join("checkpoints/ws/ckpt");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let (norm_ws, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let target = canon_ws.join("big.txt");
    let scope = restore::RestoreScope {
        norm_root: &norm_ws,
        canon_root: &canon_ws,
        allow_outside_cwd: false,
        extra_writable_dirs: &[],
    };

    let bytes1 = vec![b'a'; 1024];
    let bytes2 = vec![b'b'; 1024];
    let h1 = digest(&bytes1).expect("hash1");
    let h2 = digest(&bytes2).expect("hash2");

    let mut s1 = Session::open_persistent_in(&ckpt_dir, &canon_ws, 64 * 1024).expect("open s1");
    let tx1 = super::external::commit_external_with_session(
        &canon_ws,
        target.clone(),
        target.clone(),
        Image::Absent,
        Image::File(h1.clone()),
        Some((h1.clone(), bytes1.clone())),
        &mut s1,
    )
    .expect("commit t001");
    assert_eq!(tx1, 1);

    // Choose a quota where t002 + both blobs fits cleanly, while t001 + t002 exceeds the limit
    // and forces t001 (sole earlier holder of h1) to be evicted during t002's store_record.
    let t001_json_bytes = s1.bytes.saturating_sub(bytes1.len());
    let eviction_limit = bytes1.len() + bytes2.len() + t001_json_bytes + 120;
    s1.limit = eviction_limit;

    s1.write_blob_if_missing(&h1, &bytes1)
        .expect("pre-hook sees h1 already present");
    fs::write(&target, &bytes2).expect("write target v2");
    let tx2 = super::external::commit_external_with_session(
        &canon_ws,
        target.clone(),
        target.clone(),
        Image::File(h1.clone()),
        Image::File(h2.clone()),
        Some((h2, bytes2)),
        &mut s1,
    )
    .expect("commit t002 with eviction");
    assert_eq!(tx2, 2);

    assert!(
        !ckpt_dir.join("t001.json").exists(),
        "t001 must be evicted to satisfy quota"
    );
    assert!(
        ckpt_dir.join("t002.json").exists(),
        "t002 must remain intact on disk"
    );
    assert_eq!(
        fs::read(ckpt_dir.join(&h1)).expect("pre-blob h1 must survive eviction"),
        bytes1
    );
    drop(s1);

    let mut s2 =
        Session::open_persistent_in(&ckpt_dir, &canon_ws, eviction_limit).expect("reopen s2");
    assert!(
        s2.records.iter().any(|r| r.id == 2),
        "reloaded persistent session must retain t002 instead of bumping floor past missing h1"
    );
    let rb = Request {
        action: Action::Rollback,
        _cwd: None,
        label: None,
        target: Some("last".into()),
        paths: None,
        dry_run: false,
        force: false,
        plan_rev: None,
        session_id: None,
    }
    .execute(&mut s2, scope, 8192, cfg(), &LockConflicts::default())
    .expect("rollback t002");
    assert!(rb.contains("Rolled back"), "{rb}");
    assert_eq!(fs::read(&target).expect("restored v1"), bytes1);
}

#[test]
fn busy_scope_session_lock_does_not_block_other_scopes_or_active_probes() {
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration;

    let dir_a = TestDir::new("scope-isolation-a");
    let dir_b = TestDir::new("scope-isolation-b");
    let (_, canon_a) = crate::commit::fs_ops::anchor_workspace_boundary(dir_a.path());
    let (_, canon_b) = crate::commit::fs_ops::anchor_workspace_boundary(dir_b.path());

    // Pre-open scope A so the worker holds scope A's per-session mutex inside its closure.
    registry::with_session_for_scope(&canon_a, Some("iso-a"), |_| Ok(()))
        .expect("pre-open scope A");

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let entered_bg = Arc::clone(&entered);
    let release_bg = Arc::clone(&release);
    let canon_a_bg = canon_a.clone();
    let holder = std::thread::spawn(move || {
        registry::with_session_for_scope(&canon_a_bg, Some("iso-a"), |_| {
            entered_bg.wait();
            release_bg.wait();
            Ok(())
        })
        .expect("scope A holder")
    });

    entered.wait();

    let (tx, rx) = mpsc::channel();
    let canon_b_bg = canon_b.clone();
    std::thread::spawn(move || {
        let _ = crate::has_active_checkpoints();
        let _ = crate::has_ephemeral_checkpoints();
        let res = registry::with_session_for_scope(&canon_b_bg, Some("iso-b"), |s| {
            Ok(s.list(&canon_b_bg))
        });
        let _ = tx.send(res);
    });

    let other_result = rx
        .recv_timeout(Duration::from_millis(500))
        .expect("unrelated scope and active probes must not block on another scope's lock");
    assert!(other_result.is_ok(), "{other_result:?}");

    release.wait();
    holder.join().expect("join scope A holder");
    cleanup_persistent_test_scope(&canon_a, Some("iso-a"));
    cleanup_persistent_test_scope(&canon_b, Some("iso-b"));
}

#[tokio::test]
async fn rollback_on_verify_fail_preserves_evidence_continuity_before_and_after_followup_edit() {
    use crate::{
        EditServices, VerifyRequest, VerifyResult, VerifyRunner, run_apply_edits_with_services,
    };
    use agyrs_core::process::ExecOutput;
    use agyrs_verify::prepare_executed_verify;
    use std::future::Future;
    use std::pin::Pin;

    struct AlwaysFailRunner;
    impl VerifyRunner for AlwaysFailRunner {
        fn run<'a>(
            &'a self,
            request: VerifyRequest<'a>,
        ) -> Pin<Box<dyn Future<Output = VerifyResult> + Send + 'a>> {
            Box::pin(async move {
                VerifyResult {
                    executed: prepare_executed_verify(
                        request.command,
                        ExecOutput {
                            exit_code: Some(1),
                            stdout: String::new(),
                            stderr: "verify failed".into(),
                            timed_out: false,
                            error: None,
                        },
                        5,
                        request.max_bytes,
                    ),
                    job_id: None,
                    log_id: None,
                    pending_log: None,
                    capture_truncated: false,
                }
            })
        }
    }

    let dir = TestDir::new("rollback-evidence-continuity");
    let root = dir.path();
    let (_, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(root);
    let sid = "rb-cont";
    let file = root.join("a.txt");
    fs::write(&file, "v0\n").expect("seed a.txt");

    let mark = run_checkpoint_with_evidence(
        json!({ "action": "mark", "label": "start", "session_id": sid }),
        root,
        cfg(),
        &[],
        None,
        Some(|_| b"proof".to_vec()),
    )
    .await;
    assert!(!mark.is_error, "{}", mark.text);

    let failed = run_apply_edits_with_services(
        json!({
            "session_id": sid,
            "edits": [{ "path": "a.txt", "target": "v0", "replacement": "v1" }],
            "verify": "fail",
            "rollback_on_verify_fail": true
        }),
        root,
        cfg(),
        None,
        EditServices {
            verify_runner: Some(&AlwaysFailRunner),
            ..Default::default()
        },
    )
    .await;
    assert!(failed.is_error, "expected rollback failure");
    assert_eq!(fs::read_to_string(&file).expect("rolled back"), "v0\n");

    let (ev_after_rb, ()) =
        super::read_checkpoint_evidence(root, Some(sid), "start", false, |_| ())
            .expect("evidence after rollback");
    assert!(
        !ev_after_rb.partial,
        "clean rollback must not mark evidence partial"
    );
    assert!(ev_after_rb.events.is_empty());

    // Cold reload after rollback must also preserve discarded IDs without marking partial.
    if agyrs_core::paths::resolve_plugin_data_dir().is_some() {
        evict_scope_from_registry(&canon_ws, Some(sid));
        let (ev_cold_rb, ()) =
            super::read_checkpoint_evidence(root, Some(sid), "start", false, |_| ())
                .expect("cold evidence after rollback");
        assert!(
            !ev_cold_rb.partial,
            "reloaded evidence after rollback must stay non-partial"
        );
    }

    let list_after_rb = checkpoint(root, json!({ "action": "list", "session_id": sid })).await;
    assert!(list_after_rb.contains("start -> t000"), "{list_after_rb}");

    // Follow-up committed edit t002 crosses discarded t001 cleanly.
    let ok_edit = crate::run_apply_edits(
        json!({
            "session_id": sid,
            "edits": [{ "path": "a.txt", "target": "v0", "replacement": "v2" }]
        }),
        root,
        cfg(),
    )
    .await;
    assert!(!ok_edit.is_error, "{}", ok_edit.text);
    assert!(ok_edit.text.contains("[tx: t002]"), "{}", ok_edit.text);

    let (ev_after_t2, ()) =
        super::read_checkpoint_evidence(root, Some(sid), "start", false, |_| ())
            .expect("evidence after t002");
    assert!(
        !ev_after_t2.partial,
        "evidence after t002 must stay complete"
    );
    assert_eq!(ev_after_t2.events.len(), 1);
    assert_eq!(ev_after_t2.events[0].transaction, 2);
    assert_eq!(ev_after_t2.events[0].path, "a.txt");
    assert_eq!(
        ev_after_t2.events[0].before.as_deref(),
        Some(agyrs_core::rev::sha256_hex(b"v0\n").as_str())
    );
    assert_eq!(
        ev_after_t2.events[0].after.as_deref(),
        Some(agyrs_core::rev::sha256_hex(b"v2\n").as_str())
    );

    // Genuine missing non-discarded transaction file must still report partial = true.
    if let Some(private) = agyrs_core::paths::resolve_plugin_data_dir() {
        let scope = resolve_scope(&canon_ws, Some(sid));
        let store = private
            .join("checkpoints")
            .join(scope.workspace_key)
            .join(scope.session_key);
        let t2_file = store.join("t002.json");
        let hidden = store.join("t002.hidden");
        fs::rename(&t2_file, &hidden).expect("hide t002.json");
        let (ev_missing, ()) =
            super::read_checkpoint_evidence(root, Some(sid), "start", false, |_| ())
                .expect("evidence with missing non-discarded tx");
        assert!(
            ev_missing.partial,
            "real missing non-discarded transaction must still mark partial"
        );
        fs::rename(&hidden, &t2_file).expect("restore t002.json");
    }

    cleanup_persistent_test_scope(&canon_ws, Some(sid));
}

#[tokio::test]
async fn verify_delta_snapshot_respects_gitignore_hidden_subdirs_and_skips_symlinks() {
    use agyrs_verify::delta::Observation;

    let dir = TestDir::new("delta-snapshot-rules");
    let root = dir.path();
    let (_, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(root);
    let sid = "snap-scope";

    fs::create_dir_all(root.join("src")).expect("mkdir src");
    fs::create_dir_all(root.join("out")).expect("mkdir out");
    fs::create_dir_all(root.join("target")).expect("mkdir target");
    fs::write(root.join(".gitignore"), "*.log\nout/\n").expect("write .gitignore");
    fs::write(root.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").expect("write src/lib.rs");
    fs::write(root.join("debug.log"), "ignored log\n").expect("write debug.log");
    fs::write(root.join("out/artifact.txt"), "ignored dir\n").expect("write out/artifact.txt");
    fs::write(root.join(".env"), "SECRET=1\n").expect("write .env");
    fs::write(root.join("target/generated.rs"), "ignored target\n").expect("write target");

    // Best-effort symlink creation (Windows developer mode / privilege dependent).
    let _ = std::os::windows::fs::symlink_file(root.join("src/lib.rs"), root.join("link.rs"));

    let scanned = delta::scan_workspace_files(root).expect("scan workspace files");
    assert_eq!(
        scanned.keys().cloned().collect::<Vec<_>>(),
        vec!["src/lib.rs".to_string()],
        "scanner must emit POSIX paths and skip gitignored, hidden, default-ignored, and symlink entries"
    );

    let observe = |errors: &[&str], status, tests| Observation {
        fingerprints: errors
            .iter()
            .map(|error| agyrs_core::rev::sha256_hex(error.as_bytes()))
            .collect(),
        status,
        tests,
        test_count: None,
        outcomes: Default::default(),
        error_labels: Vec::new(),
    };

    let receipt = delta::Recording::begin(root, Some(sid), "check", "bash", root)
        .await
        .expect("begin baseline")
        .finish(observe(&["old-err"], "failed", "ran"))
        .await
        .expect("finish baseline");
    assert!(
        receipt.ends_with(" failed"),
        "verify --record must not degrade to incomplete: {receipt}"
    );

    // Mutating ignored or untracked hidden files must not make baseline stale.
    fs::write(root.join("debug.log"), "mutated log\n").expect("mutate log");
    fs::write(root.join("out/more.txt"), "extra ignored\n").expect("add ignored file");
    fs::write(root.join(".env"), "SECRET=2\n").expect("mutate .env");
    let first = delta::report(root, Some(sid), None, None)
        .await
        .expect("report after ignored/hidden edits");
    assert_eq!(first.state, "first_run");

    checkpoint(
        root,
        json!({ "action": "mark", "label": "start", "session_id": sid }),
    )
    .await;

    let edit = crate::run_apply_edits(
        json!({
            "session_id": sid,
            "edits": [{ "path": "src/lib.rs", "target": "1", "replacement": "2" }]
        }),
        root,
        cfg(),
    )
    .await;
    assert!(!edit.is_error, "{}", edit.text);

    let receipt2 = delta::Recording::begin(root, Some(sid), "check", "bash", root)
        .await
        .expect("begin followup")
        .finish(observe(&[], "passed", "ran"))
        .await
        .expect("finish followup");
    assert!(
        receipt2.ends_with(" passed"),
        "follow-up verify must stay passed: {receipt2}"
    );

    let summary = delta::verified_summary(root, sid, "start")
        .await
        .expect("matched verify_delta summary");
    assert_eq!(
        summary,
        delta::Summary {
            verify: "passed".into(),
            new: 0,
            resolved: 1,
            existing: 0,
            tests: "ran".into(),
            complete: true,
        }
    );

    cleanup_persistent_test_scope(&canon_ws, Some(sid));
}

#[test]
fn ephemeral_external_hook_reuses_pre_blob_without_already_exists_or_history_loss() {
    let dir = TestDir::new("ext-ephemeral-hook");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let (norm_ws, canon_ws) = crate::commit::fs_ops::anchor_workspace_boundary(&ws);
    let scope = restore::RestoreScope {
        norm_root: &norm_ws,
        canon_root: &canon_ws,
        allow_outside_cwd: false,
        extra_writable_dirs: &[],
    };

    let mut session =
        Session::open_in(&dir.path().join("private/tx"), 64 * 1024).expect("open ephemeral");
    assert!(!session.persistent, "expected non-persistent session");

    // Seed prior t001 and mark label so we can verify external commit does not wipe history.
    let seed_path = canon_ws.join("seed.txt");
    fs::write(&seed_path, "seed-v1\n").expect("write seed");
    let mut seed_plan = PlannedWrite::new_write(seed_path, "seed.txt".into(), false);
    seed_plan.source = crate::types::DiskSnapshot::regular(b"seed-v0\n".to_vec(), None);
    seed_plan.new_bytes = b"seed-v1\n".to_vec();
    assert_eq!(
        session
            .record(&canon_ws, &[seed_plan], &[], &[])
            .expect("record t001"),
        1
    );
    mark_label_in_session(&mut session, &canon_ws, Some("before_hook".into()))
        .expect("mark before_hook");

    // Simulate external hook pre-capture writing pre-blob for an existing file not yet in `blobs`.
    let ext_path = canon_ws.join("ext.txt");
    let before_bytes = b"ext-v0\n".to_vec();
    let after_bytes = b"ext-v1\n".to_vec();
    let h_before = digest(&before_bytes).expect("hash before");
    let h_after = digest(&after_bytes).expect("hash after");
    fs::write(&ext_path, &before_bytes).expect("seed ext");
    session
        .write_blob_if_missing(&h_before, &before_bytes)
        .expect("pre-hook write blob");
    assert!(session.dir.join(&h_before).is_file());
    assert!(!session.blobs.contains_key(&h_before));

    fs::write(&ext_path, &after_bytes).expect("external write");
    let tx2 = super::external::commit_external_with_session(
        &canon_ws,
        ext_path.clone(),
        ext_path.clone(),
        Image::File(h_before.clone()),
        Image::File(h_after.clone()),
        Some((h_after.clone(), after_bytes)),
        &mut session,
    )
    .expect("ephemeral external commit must reuse verified pre-blob without AlreadyExists");
    assert_eq!(tx2, 2);
    assert_eq!(
        session.floor, 0,
        "prior checkpoint history must remain intact"
    );
    assert_eq!(session.records.len(), 2);
    assert_eq!(session.resolve(&canon_ws, "before_hook"), Ok(1));
    assert!(session.blobs.contains_key(&h_before));
    assert!(session.blobs.contains_key(&h_after));

    let rb = Request {
        action: Action::Rollback,
        _cwd: None,
        label: None,
        target: Some("before_hook".into()),
        paths: None,
        dry_run: false,
        force: false,
        plan_rev: None,
        session_id: None,
    }
    .execute(&mut session, scope, 8192, cfg(), &LockConflicts::default())
    .expect("rollback external commit in ephemeral session");
    assert!(rb.contains("Rolled back"), "{rb}");
    assert_eq!(fs::read(&ext_path).expect("restored ext"), before_bytes);

    // Mismatched existing blob on disk in non-persistent mode must still error rather than reuse.
    let mut corrupt_session = Session::open_in(&dir.path().join("private/corrupt"), 64 * 1024)
        .expect("open corrupt session");
    let bad_bytes = b"expected-content\n".to_vec();
    let bad_hash = digest(&bad_bytes).expect("hash expected");
    fs::write(corrupt_session.dir.join(&bad_hash), b"tampered").expect("plant corrupt blob");
    let mut bad_plan = PlannedWrite::new_write(canon_ws.join("bad.txt"), "bad.txt".into(), false);
    bad_plan.new_bytes = bad_bytes;
    assert!(
        corrupt_session
            .record(&canon_ws, &[bad_plan], &[], &[])
            .is_err(),
        "mismatched existing blob in ephemeral session must fail instead of silently reusing"
    );
}

#[test]
fn reload_advances_floor_across_missing_evicted_record_when_meta_lags() {
    let dir = TestDir::new("reload-lagging-meta-gap");
    let root = dir.path().join("workspace");
    fs::create_dir_all(&root).expect("mkdir ws");
    let canon_root = agyrs_core::paths::canonicalize_best_effort(&root);
    let store = dir.path().join("private/session");

    let file_a = canon_root.join("a.txt");
    let file_b = canon_root.join("b.txt");
    fs::write(&file_a, b"a0\n").expect("seed a");
    fs::write(&file_b, b"b0\n").expect("seed b");

    let mut session = Session::open_persistent_in(&store, &canon_root, 128 * 1024).expect("open");
    mark_label_in_session(&mut session, &canon_root, Some("start".into())).expect("mark start");

    let mut p1 = PlannedWrite::new_write(file_a.clone(), "a.txt".into(), false);
    p1.source = crate::types::DiskSnapshot::regular(b"a0\n".to_vec(), None);
    p1.new_bytes = b"a1\n".to_vec();
    fs::write(&file_a, &p1.new_bytes).expect("write a1");
    assert_eq!(
        session.record(&canon_root, &[p1], &[], &[]).expect("t001"),
        1
    );

    // Snapshot meta.json at floor=0, latest=1, labels={"start": 0} before quota eviction.
    let stale_meta = fs::read(store.join("meta.json")).expect("read stale meta");

    let mut p2 = PlannedWrite::new_write(file_b.clone(), "b.txt".into(), false);
    p2.source = crate::types::DiskSnapshot::regular(b"b0\n".to_vec(), None);
    p2.new_bytes = b"b1\n".to_vec();
    fs::write(&file_b, &p2.new_bytes).expect("write b1");
    assert_eq!(
        session.record(&canon_root, &[p2], &[], &[]).expect("t002"),
        2
    );

    // Simulate quota eviction deleting t001.json followed by a failed meta.json rewrite.
    fs::remove_file(store.join("t001.json")).expect("evict t001");
    fs::write(store.join("meta.json"), &stale_meta).expect("restore lagging meta");

    let reopened = Session::open_persistent_in(&store, &canon_root, 128 * 1024).expect("reopen");
    assert_eq!(reopened.floor, 1, "missing evicted t001 must advance floor");
    assert_eq!(reopened.latest, 2);
    assert_eq!(reopened.records.len(), 1);
    assert_eq!(reopened.records[0].id, 2);
    assert!(
        reopened.resolve(&canon_root, "start").is_err(),
        "expired pre-eviction label must not resurrect"
    );
    assert!(
        reopened.resolve(&canon_root, "t000").is_err(),
        "targets behind missing t001 must stay unreachable"
    );
    assert_eq!(reopened.resolve(&canon_root, "t001"), Ok(1));

    // Persisted meta.json must also reflect the repaired floor.
    let persisted: Value =
        serde_json::from_slice(&fs::read(store.join("meta.json")).expect("repaired meta"))
            .expect("json");
    assert_eq!(persisted["floor"], 1);
    assert_eq!(persisted["latest"], 2);
}

#[tokio::test]
async fn checkpoint_diff_preserves_case_only_chained_and_multi_hop_renames() {
    // 1. Single CaseOnlyRename (`foo.txt -> Foo.txt`) renders once without duplication,
    //    and chaining `Foo.txt -> bar.txt` preserves the net `foo.txt -> bar.txt` edge.
    let case_dir = TestDir::new("checkpoint-case-chain-rename");
    let case_root = case_dir.path();
    fs::write(case_root.join("foo.txt"), "foo-content\n").expect("seed foo.txt");
    checkpoint(case_root, json!({"action": "mark", "label": "base"})).await;

    apply(
        case_root,
        json!([{"path": "foo.txt", "rename_to": "Foo.txt"}]),
    )
    .await;
    let single_case = checkpoint(case_root, json!({"action": "diff", "target": "base"})).await;
    let single_edges: Vec<&str> = single_case
        .lines()
        .filter(|line| line.contains(" -> "))
        .collect();
    assert_eq!(
        single_edges.len(),
        1,
        "single case-only rename must appear once in diff: {single_case}"
    );
    assert!(
        single_edges[0].contains("foo.txt -> ") && single_edges[0].ends_with("Foo.txt"),
        "unexpected single case-only rename edge: {single_case}"
    );

    apply(
        case_root,
        json!([{"path": "Foo.txt", "rename_to": "bar.txt"}]),
    )
    .await;
    let chained = checkpoint(case_root, json!({"action": "diff", "target": "base"})).await;
    let chained_edges: Vec<&str> = chained
        .lines()
        .filter(|line| line.contains(" -> "))
        .collect();
    assert_eq!(
        chained_edges.len(),
        1,
        "chained case-only rename must emit one net rename edge: {chained}"
    );
    assert!(
        chained_edges[0].contains("foo.txt -> ") && chained_edges[0].ends_with("bar.txt"),
        "expected net foo.txt -> bar.txt rename edge: {chained}"
    );

    // 2. Multi-hop cross-path rename chain (`a.txt -> b.txt -> c.txt`) collapses to `a.txt -> c.txt`.
    let hop_dir = TestDir::new("checkpoint-multi-hop-rename");
    let hop_root = hop_dir.path();
    fs::write(hop_root.join("a.txt"), "hop-content\n").expect("seed a.txt");
    checkpoint(hop_root, json!({"action": "mark", "label": "base"})).await;
    apply(hop_root, json!([{"path": "a.txt", "rename_to": "b.txt"}])).await;
    apply(hop_root, json!([{"path": "b.txt", "rename_to": "c.txt"}])).await;
    let multi_hop = checkpoint(hop_root, json!({"action": "diff", "target": "base"})).await;
    let hop_edges: Vec<&str> = multi_hop
        .lines()
        .filter(|line| line.contains(" -> "))
        .collect();
    assert_eq!(
        hop_edges.len(),
        1,
        "multi-hop rename must emit one net rename edge: {multi_hop}"
    );
    assert!(
        hop_edges[0].contains("a.txt -> ") && hop_edges[0].ends_with("c.txt"),
        "expected net a.txt -> c.txt rename edge: {multi_hop}"
    );
    assert!(
        !multi_hop.contains("b.txt"),
        "intermediate hop must not appear in net diff: {multi_hop}"
    );
}

#[tokio::test]
async fn snapshot_transactions_keep_case_only_rename_after_delete_and_lowercase_recreate() {
    let dir = TestDir::new("checkpoint-case-recreate-tx");
    let root = dir.path();
    let (_, canon) = crate::commit::fs_ops::anchor_workspace_boundary(root);
    fs::write(root.join("foo.txt"), "v1\n").expect("seed foo.txt");
    checkpoint(root, json!({"action": "mark", "label": "base"})).await;

    apply(root, json!([{"path": "foo.txt", "rename_to": "Foo.txt"}])).await;
    apply(root, json!([{"path": "Foo.txt", "delete": true}])).await;
    apply(root, json!([{"path": "foo.txt", "create": "v2\n"}])).await;

    let (tx_ids_rolling, renames_rolling, tx_ids_diff, renames_diff) =
        registry::with_session_for_scope(&canon, None, |s| {
            let base_id = s.resolve(&canon, "base")?;
            let (changes_roll, range_roll) =
                snapshot::since_selected(s, &canon, base_id, None, false, true)?;
            let snap_roll = snapshot::snapshot_from_session(s, changes_roll, range_roll);
            let (changes_diff, range_diff) =
                snapshot::since_selected(s, &canon, base_id, None, false, false)?;
            let snap_diff = snapshot::snapshot_from_session(s, changes_diff, range_diff);
            Ok((
                snap_roll
                    .transactions
                    .iter()
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>(),
                snap_roll.renames,
                snap_diff
                    .transactions
                    .iter()
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>(),
                snap_diff.renames,
            ))
        })
        .expect("inspect session snapshot");

    assert_eq!(
        tx_ids_rolling,
        vec![1, 2, 3],
        "rollback snapshot must retain earlier CaseOnlyRename transaction"
    );
    assert_eq!(
        tx_ids_diff,
        vec![1, 2, 3],
        "diff snapshot must retain earlier CaseOnlyRename transaction"
    );
    assert!(
        renames_rolling.is_empty() && renames_diff.is_empty(),
        "deleting Foo.txt before recreating foo.txt must end the earlier rename"
    );

    let diff = checkpoint(root, json!({"action": "diff", "target": "base"})).await;
    assert!(
        !diff.contains(" -> "),
        "delete and lowercase recreate must not emit a rename edge: {diff}"
    );
    assert!(
        diff.contains("-v1") && diff.contains("+v2"),
        "expected content diff for recreated foo.txt: {diff}"
    );
}
