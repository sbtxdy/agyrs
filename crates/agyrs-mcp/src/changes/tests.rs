use super::verification::{Summary, TestEvidence};
use super::*;
use agyrs_core::rev::sha256_hex;
use std::path::PathBuf;

fn render(
    journal: &CheckpointEvidence,
    target: &str,
    current: &WorktreeEvidence,
    source: Option<&dyn DeltaSource>,
    limit: usize,
) -> ToolOutput {
    render_page(
        journal,
        target,
        current,
        source,
        limit,
        &Request::default(),
        true,
    )
}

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
fn changes_pages_prioritize_anomalies_and_reject_stale_evidence() {
    let start = evidence(&[("file", "seed")]);
    let mut tx = journal(&start);
    for id in 3..60 {
        tx.events.push(event(id, "file", "seed", "seed"));
    }
    let now = evidence(&[("file", "manual")]);
    let receipt = render(&tx, "task", &now, None, 2048);
    let first = receipt.structured_content.as_ref().unwrap();
    assert_eq!(first["totals"]["transactions"], 57);
    for key in ["unknown", "external", "net"] {
        assert_eq!(first["totals"][key], 1, "{first}");
        assert_eq!(first[key][0]["path"], "file", "{first}");
    }
    let mut page = first.clone();
    let mut rows = Vec::new();
    loop {
        rows.extend(page["transactions"].as_array().unwrap().iter().cloned());
        let Some(args) = page["cursor"].get("arguments") else {
            break;
        };
        let request: Request = serde_json::from_value(args.clone()).unwrap();
        let output = render_page(&tx, "task", &now, None, 2048, &request, true);
        assert!(!output.is_error, "{}", output.text);
        page = output.structured_content.unwrap();
        assert!(rows.len() <= tx.events.len());
    }
    assert_eq!(rows, tx.events.iter().map(event_row).collect::<Vec<_>>());
    let request: Request = serde_json::from_value(first["cursor"]["arguments"].clone()).unwrap();
    assert!(render_page(&tx, "task", &start, None, 2048, &request, true).is_error);
    let small = Request {
        cwd: Some(r"D:\agyrs".into()),
        session_id: Some("sample".into()),
        ..Default::default()
    };
    let narrow = render_page(&tx, "task", &now, None, 1024, &small, true);
    assert!(narrow.text.contains("unknown=1"), "{}", narrow.text);
    assert!(narrow.structured_content.as_ref().unwrap()["cursor"].is_object());
    assert_eq!(
        narrow,
        agyrs_core::budget::clamp_tool_output_to_wire_bytes(narrow.clone(), 1024)
    );
}

#[test]
fn resume_marks_incomplete_evidence_and_points_to_the_first_detail_page() {
    let state = evidence(&[("file", "seed")]);
    let mut tx = journal(&state);
    let request = Request {
        resume: true,
        ..Default::default()
    };
    let complete = render_page(&tx, "task", &state, None, 4096, &request, false);
    assert!(!complete.text.contains("[partial]"));
    tx.events = (3..9).map(|id| event(id, "file", "seed", "seed")).collect();
    for (limit, mcp) in [(1024, true), (4096, true), (4096, false)] {
        let out = render_page(&tx, "task", &state, None, limit, &request, mcp);
        let data = out.structured_content.as_ref().unwrap();
        assert_eq!(data["complete"], false);
        let cursor = &data["cursor"]["arguments"];
        assert_eq!(cursor["result_offset"], 0);
        assert!(out.text.contains("[resume] [partial]"), "{}", out.text);
        assert!(out.text.contains(cursor["expected_rev"].as_str().unwrap()));
        if limit == 1024 {
            assert!(out.text.contains("result_offset=0"));
        }
        if mcp {
            assert_eq!(
                out,
                agyrs_core::budget::clamp_tool_output_to_wire_bytes(out.clone(), limit)
            );
        }
    }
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
                verify: "passed".into(),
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
        json!({"new":1,"resolved":2,"existing":3,"verify":"passed","tests":"zero","complete":false})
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
        let summary = json!({"new":0,"resolved":0,"existing":0,"verify":"passed","tests":tests,"complete":true});
        assert_eq!(
            serde_json::from_value::<Summary>(summary).is_ok(),
            tests != "fake"
        );
    }
    assert!(
        serde_json::from_value::<Summary>(
            json!({"new":-1,"resolved":0,"existing":0,"verify":"passed","tests":"ran","complete":true})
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

struct TempWorkspaceGuard {
    dir: PathBuf,
    canon: PathBuf,
}

impl TempWorkspaceGuard {
    fn new(label: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agyrs-mcp-changes-{label}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).expect("create exclusive temp workspace");
        let canon = agyrs_core::paths::canonicalize_best_effort(&dir);
        Self { dir, canon }
    }

    fn run_git(&self, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_git(&self) {
        self.run_git(&["init"]);
        self.run_git(&["config", "user.name", "Tester"]);
        self.run_git(&["config", "user.email", "tester@example.com"]);
        self.run_git(&["config", "commit.gpgsign", "false"]);
    }

    fn commit_all(&self, msg: &str) {
        self.run_git(&["add", "-A"]);
        self.run_git(&["commit", "-m", msg]);
    }
}

impl Drop for TempWorkspaceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct FailingEditBackend;

impl crate::edit_services::EditSessionBackend for FailingEditBackend {
    fn run_verify<'a>(
        &'a self,
        req: agyrs_edits::VerifyRequest<'a>,
        _standalone: bool,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = agyrs_edits::VerifyResult> + Send + 'a>>
    {
        Box::pin(async move {
            agyrs_edits::VerifyResult {
                executed: agyrs_verify::prepare_executed_verify(
                    req.command,
                    agyrs_core::process::ExecOutput {
                        exit_code: Some(1),
                        stdout: String::new(),
                        stderr: "verify failed".into(),
                        timed_out: false,
                        error: None,
                    },
                    5,
                    req.max_bytes,
                ),
                job_id: None,
                log_id: None,
                pending_log: None,
                capture_truncated: false,
            }
        })
    }

    fn lock_owners<'a>(
        &'a self,
        _path: &'a Path,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<agyrs_edits::LockOwner>> + Send + 'a>>
    {
        Box::pin(async { Vec::new() })
    }
}

fn resident_config() -> ToolRuntimeConfig {
    ToolRuntimeConfig {
        workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
        ..Default::default()
    }
}

#[tokio::test]
async fn rollback_on_verify_fail_keeps_changes_complete_before_and_after_next_edit() {
    if !crate::isolated_plugin_data::in_child() {
        return;
    }
    let ws = TempWorkspaceGuard::new("rb-complete");
    std::fs::create_dir_all(ws.dir.join("src")).expect("mkdir src");
    std::fs::write(ws.dir.join("src/app.rs"), "fn main() { /* v0 */ }\n").expect("seed app.rs");
    ws.init_git();
    ws.commit_all("init");

    let sid = "mcp-rb-cont";
    let config = resident_config();
    let services = crate::edit_services::EditServices::with_backend(
        std::sync::Arc::new(FailingEditBackend),
        true,
        false,
    );
    let analyzer: std::sync::Arc<dyn agyrs_core::AstAnalyzer> =
        std::sync::Arc::new(agyrs_outline::TreeSitterAstAnalyzer);

    let mark = services
        .checkpoint(
            json!({ "action": "mark", "label": "start", "session_id": sid }),
            &ws.dir,
            config,
            ToolCallOverrides::default(),
        )
        .await;
    assert!(!mark.is_error, "{}", mark.text);

    let failed = services
        .apply(
            json!({
                "session_id": sid,
                "edits": [{ "path": "src/app.rs", "target": "v0", "replacement": "v1" }],
                "verify": "fail",
                "rollback_on_verify_fail": true
            }),
            &ws.dir,
            config,
            std::sync::Arc::clone(&analyzer),
            ToolCallOverrides::default(),
        )
        .await;
    assert!(failed.is_error, "expected verify rollback failure");
    assert_eq!(
        std::fs::read_to_string(ws.dir.join("src/app.rs")).expect("read rolled back"),
        "fn main() { /* v0 */ }\n"
    );

    let after_rb = run_changes(
        json!({ "target": "start", "session_id": sid }),
        &ws.dir,
        config,
        ToolCallOverrides::default(),
        true,
    )
    .await
    .structured_content
    .expect("changes after rollback");
    assert_eq!(after_rb["complete"], true, "{after_rb}");
    assert_eq!(after_rb["unknown"], json!([]));
    assert_eq!(after_rb["transactions"], json!([]));
    assert_eq!(after_rb["external"], json!([]));

    let ok = services
        .apply(
            json!({
                "session_id": sid,
                "edits": [{ "path": "src/app.rs", "target": "v0", "replacement": "v2" }]
            }),
            &ws.dir,
            config,
            analyzer,
            ToolCallOverrides::default(),
        )
        .await;
    assert!(!ok.is_error, "{}", ok.text);

    let after_t2 = run_changes(
        json!({ "target": "start", "session_id": sid }),
        &ws.dir,
        config,
        ToolCallOverrides::default(),
        true,
    )
    .await
    .structured_content
    .expect("changes after t002");
    assert_eq!(after_t2["complete"], true, "{after_t2}");
    assert_eq!(after_t2["unknown"], json!([]));
    assert_eq!(after_t2["external"], json!([]));
    let txs = after_t2["transactions"]
        .as_array()
        .expect("transactions array");
    assert_eq!(txs.len(), 1, "{after_t2}");
    assert_eq!(txs[0]["id"], "t002");
    assert_eq!(txs[0]["path"], "src/app.rs");
    assert_eq!(txs[0]["status"], "modified");
    assert_eq!(
        after_t2["net"],
        json!([{ "path": "src/app.rs", "status": "modified" }])
    );
}

#[tokio::test]
async fn failure_context_captures_once_per_read_and_detects_external_drift() {
    use crate::edit_services::{
        SNAPSHOT_CAPTURES, diagnostic_files, diagnostic_files_for_run,
        ensure_verify_delta_snapshot_provider,
    };
    use agyrs_edits::verify_delta::Recording;
    use std::fs;

    if !crate::isolated_plugin_data::in_child() {
        return;
    }
    let ws = TempWorkspaceGuard::new("failure-context");
    let src = ws.dir.join("src");
    fs::create_dir(&src).expect("create src");
    let file = src.join("lib.rs");
    fs::write(&file, "old").expect("seed");
    let root = src.join("..");
    let session = "failure-context";
    ensure_verify_delta_snapshot_provider();
    let record = || async {
        let run = Recording::begin(&root, Some(session), "check", "bash", &src)
            .await
            .expect("begin");
        let id = run.id().to_owned();
        let status = run
            .finish_status(agyrs_verify::delta::Observation {
                fingerprints: [sha256_hex(b"error")].into(),
                status: "failed",
                tests: "ran",
                test_count: None,
            })
            .await
            .expect("finish");
        assert_eq!(status, "failed");
        id
    };
    let baseline = record().await;
    let current = record().await;
    let errors = [r"src\lib.rs:1:1: error: missing name".to_string()];
    let read = |id: &str| {
        let before = SNAPSHOT_CAPTURES.get();
        let (files, report) = diagnostic_files_for_run(&root, &errors, session, id);
        assert_eq!(SNAPSHOT_CAPTURES.get() - before, 1);
        (files, report.expect("read verification"))
    };

    let expected_source = diagnostic_files(&root, &errors);
    let (initial, report) = read(&current);
    assert_eq!(report.state, "compared");
    assert_eq!(report.baseline.as_ref(), Some(&baseline));
    assert_eq!(initial, expected_source);
    assert_eq!(initial["files"][0]["sha256"], sha256_hex(b"old"));
    assert_eq!(read(&baseline).1.state, "first_run");
    assert_eq!(read("missing").1.state, "current_not_found");

    fs::write(&file, "new").expect("external edit");
    let (changed, report) = read(&current);
    assert_eq!(report.state, "stale");
    assert_eq!(changed["files"][0]["sha256"], sha256_hex(b"new"));

    // The visible file matches the record again, but an oversized file prevents comparison.
    fs::write(&file, "old").expect("restore");
    fs::File::create(ws.dir.join("large.bin"))
        .expect("create large file")
        .set_len(2 * 1024 * 1024 + 1)
        .expect("exceed per-file limit");
    let (partial, report) = read(&current);
    assert_eq!(partial["partial"], true);
    assert_eq!(partial["files"], initial["files"]);
    assert_eq!(report.state, "incomplete");
}

#[tokio::test]
async fn verify_delta_and_worktree_evidence_match_byte_for_byte_with_gitignore_dotfiles_subdirs_and_symlinks()
 {
    use agyrs_verify::delta::Observation;

    if !crate::isolated_plugin_data::in_child() {
        return;
    }

    // 1. Direct fallback vs capture_worktree_evidence parity on non-git workspace with subdirs,
    //    .gitignore rules, untracked dotfiles, and best-effort symlink.
    let plain = TempWorkspaceGuard::new("snapshot-parity-plain");
    std::fs::create_dir_all(plain.dir.join("src/sub")).expect("mkdir src/sub");
    std::fs::create_dir_all(plain.dir.join("out")).expect("mkdir out");
    std::fs::write(plain.dir.join(".gitignore"), "*.log\nout/\n").expect("write .gitignore");
    std::fs::write(plain.dir.join("src/sub/mod.rs"), "pub const X: i32 = 1;\n")
        .expect("write mod.rs");
    std::fs::write(plain.dir.join("temp.log"), "ignored\n").expect("write temp.log");
    std::fs::write(plain.dir.join("out/gen.txt"), "ignored dir\n").expect("write gen.txt");
    std::fs::write(plain.dir.join(".env"), "SECRET=1\n").expect("write .env");
    #[cfg(windows)]
    let _ = std::os::windows::fs::symlink_file(
        plain.dir.join("src/sub/mod.rs"),
        plain.dir.join("link.rs"),
    );
    #[cfg(unix)]
    let _ = std::os::unix::fs::symlink(plain.dir.join("src/sub/mod.rs"), plain.dir.join("link.rs"));

    let plain_ev = capture_worktree_evidence(&plain.canon, &|| false);
    assert!(!plain_ev.partial, "plain capture must be complete");
    let scanned =
        agyrs_edits::verify_delta::scan_workspace_files(&plain.canon).expect("fallback scan");
    assert_eq!(scanned, plain_ev.files);
    assert_eq!(
        agyrs_edits::verify_delta::fingerprint_files(&scanned),
        agyrs_edits::verify_delta::fingerprint_files(&plain_ev.files)
    );
    assert_eq!(
        scanned.keys().cloned().collect::<Vec<_>>(),
        vec!["src/sub/mod.rs".to_string()]
    );

    // 2. End-to-end Git repo with tracked dotfiles (.gitignore, .hidden), ignored files/dirs,
    //    untracked .env, subdirs, and best-effort symlink: verify_delta + changes match cleanly.
    let ws = TempWorkspaceGuard::new("snapshot-parity-git");
    std::fs::create_dir_all(ws.dir.join("src")).expect("mkdir src");
    std::fs::write(ws.dir.join(".gitignore"), "*.log\nout/\n").expect("write .gitignore");
    std::fs::write(ws.dir.join(".hidden"), "tracked-dot\n").expect("write .hidden");
    std::fs::write(ws.dir.join("src/lib.rs"), "fn f() { old(); }\n").expect("write src/lib.rs");
    ws.init_git();
    ws.commit_all("init");

    std::fs::create_dir_all(ws.dir.join("out")).expect("mkdir out");
    std::fs::write(ws.dir.join("debug.log"), "ignored log\n").expect("write debug.log");
    std::fs::write(ws.dir.join("out/build.bin"), "ignored out\n").expect("write build.bin");
    std::fs::write(ws.dir.join(".env"), "SECRET=1\n").expect("write .env");
    #[cfg(windows)]
    let _ = std::os::windows::fs::symlink_file(ws.dir.join("src/lib.rs"), ws.dir.join("alias.rs"));
    #[cfg(unix)]
    let _ = std::os::unix::fs::symlink(ws.dir.join("src/lib.rs"), ws.dir.join("alias.rs"));

    crate::edit_services::ensure_verify_delta_snapshot_provider();

    let sid = "mcp-snap-align";
    let config = resident_config();
    let services = crate::edit_services::EditServices::default();
    let analyzer: std::sync::Arc<dyn agyrs_core::AstAnalyzer> =
        std::sync::Arc::new(agyrs_outline::TreeSitterAstAnalyzer);
    let observe = |errors: &[&str], status, tests| Observation {
        fingerprints: errors
            .iter()
            .map(|error| sha256_hex(error.as_bytes()))
            .collect(),
        status,
        tests,
        test_count: None,
    };

    let base_receipt =
        agyrs_edits::verify_delta::Recording::begin(&ws.dir, Some(sid), "check", "bash", &ws.dir)
            .await
            .expect("begin baseline")
            .finish(observe(&["err-old", "err-same"], "failed", "ran"))
            .await
            .expect("finish baseline");
    assert!(
        base_receipt.ends_with(" failed"),
        "baseline must not be incomplete: {base_receipt}"
    );

    let mark = services
        .checkpoint(
            json!({ "action": "mark", "label": "start", "session_id": sid }),
            &ws.dir,
            config,
            ToolCallOverrides::default(),
        )
        .await;
    assert!(!mark.is_error, "{}", mark.text);

    // Mutate ignored and untracked hidden files between verify and edit.
    std::fs::write(ws.dir.join("debug.log"), "updated log\n").expect("mutate debug.log");
    std::fs::write(ws.dir.join(".env"), "SECRET=2\n").expect("mutate .env");

    let applied = services
        .apply(
            json!({
                "session_id": sid,
                "edits": [{ "path": "src/lib.rs", "target": "old", "replacement": "new" }]
            }),
            &ws.dir,
            config,
            analyzer,
            ToolCallOverrides::default(),
        )
        .await;
    assert!(!applied.is_error, "{}", applied.text);

    let next_receipt =
        agyrs_edits::verify_delta::Recording::begin(&ws.dir, Some(sid), "check", "bash", &ws.dir)
            .await
            .expect("begin followup")
            .finish(observe(&["err-same"], "failed", "ran"))
            .await
            .expect("finish followup");
    assert!(
        next_receipt.ends_with(" failed"),
        "followup must not be incomplete: {next_receipt}"
    );

    let delta_out = crate::verify_delta::run(
        json!({ "session_id": sid, "checkpoint": "start" }),
        &ws.dir,
        None,
    )
    .await
    .structured_content
    .expect("verify_delta report");
    let expected_summary = json!({
        "verify": "failed",
        "new": 0,
        "resolved": 1,
        "existing": 1,
        "tests": "ran",
        "complete": true
    });
    assert_eq!(delta_out["state"], "compared", "{delta_out}");
    assert_eq!(delta_out["summary"], expected_summary, "{delta_out}");

    let changes_out = run_changes(
        json!({ "target": "start", "session_id": sid }),
        &ws.dir,
        config,
        ToolCallOverrides::default(),
        true,
    )
    .await
    .structured_content
    .expect("changes report");
    assert_eq!(changes_out["complete"], true, "{changes_out}");
    assert_eq!(
        changes_out["verify_delta"], expected_summary,
        "{changes_out}"
    );
    assert_eq!(
        changes_out["net"],
        json!([{ "path": "src/lib.rs", "status": "modified" }])
    );
}
