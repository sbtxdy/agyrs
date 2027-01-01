use super::*;
use crate::tests::{TestDir, isolated_plugin_data};
use serde_json::json;

async fn record(root: &Path, status: &'static str, count: u64) -> String {
    let run = Recording::begin(root, Some("selectors"), "check", "bash", root)
        .await
        .expect("begin verification");
    let id = run.id().to_owned();
    run.finish(Observation {
        fingerprints: BTreeSet::new(),
        status,
        tests: "ran",
        test_count: Some(count),
        outcomes: Default::default(),
        error_labels: Vec::new(),
    })
    .await
    .expect("finish verification");
    id
}

#[tokio::test]
async fn queries_do_not_create_or_prune_checkpoint_storage() {
    let limit = storage::MIN_CHECKPOINT_MAX_BYTES;
    if !isolated_plugin_data::in_child_with_env(&[(
        storage::ENV_CHECKPOINT_MAX_BYTES,
        &limit.to_string(),
    )]) {
        return;
    }
    let workspace = TestDir::new("delta-read-only");
    let root = &canonicalize_best_effort(workspace.path());
    let id = Some("selectors");
    let query = || report(root, id, None, None);
    let checkpoints = resolve_plugin_data_dir().unwrap().join("checkpoints");
    assert_eq!(query().await.unwrap().state, "no_baseline");
    assert_eq!(
        report_selected(root, id, None, None, Some("unknown".into()))
            .await
            .unwrap()
            .state,
        "current_not_found"
    );
    assert!(!checkpoints.exists());

    let run = record(root, "passed", 1).await;
    registry::evict_scope_from_registry(root, id);
    let verification_only = query().await.unwrap();
    assert_eq!(verification_only.state, "first_run");
    assert_eq!(verification_only.current.as_ref(), Some(&run));
    let scope = registry::resolve_scope(root, id);
    let dir = checkpoints
        .join(&scope.workspace_key)
        .join(&scope.session_key);
    let open_writer = || Session::open_persistent_in(&dir, root, limit * 2).unwrap();
    {
        let mut writer = open_writer();
        let _tx = writer.acquire_tx_lock().unwrap();
        // Each blob fits the reader's budget, but the pair plus both indices do not.
        for n in 1..=2 {
            let name = format!("{n}.txt");
            let mut plan = crate::types::PlannedWrite::new_write(root.join(&name), name, false);
            plan.new_bytes = vec![n; limit / 2];
            writer.record(root, &[plan], &[], &[]).unwrap();
        }
        assert_eq!(writer.records.len(), 2);
    }
    let contents = || {
        fs::read_dir(&dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name(),
                    sha256_hex(&fs::read(entry.path()).unwrap()),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    let before = contents();
    assert_eq!(query().await.unwrap().state, "expired");
    let (linked, ()) = report_run_with_snapshot(root, "selectors", &run, |path| {
        (scan_workspace_files(path), ())
    });
    assert_eq!(linked.unwrap().state, "expired");
    assert_eq!(contents(), before);
    assert!(registry::peek_session(&scope, |_| ()).is_none());
    let reopened = open_writer();
    assert_eq!(reopened.floor, 0);
    assert_eq!(reopened.records.len(), 2);
    assert_eq!(reopened.resolve(root, "t001"), Ok(1));
}

#[tokio::test]
async fn delta_expires_an_unexplained_gap_but_changes_keeps_partial_evidence() {
    if !isolated_plugin_data::in_child() {
        return;
    }
    let workspace = TestDir::new("delta-gap");
    let root = &canonicalize_best_effort(workspace.path());
    let id = Some("selectors");
    record(root, "passed", 1).await;
    let dir = registry::with_session_for_scope(root, id, |session| {
        crate::journal::actions::mark_label_in_session(session, root, Some("start".into()))?;
        let mut plan = crate::types::PlannedWrite::new_write(root.join("a"), "a".into(), false);
        plan.new_bytes = b"changed".to_vec();
        session.record(root, &[plan], &[], &[]).unwrap();
        Ok(session.dir.clone())
    })
    .unwrap();
    record(root, "passed", 1).await;
    registry::evict_scope_from_registry(root, id);
    let query = || report(root, id, None, None);
    assert_eq!(query().await.unwrap().state, "compared");

    let meta_path = dir.join("meta.json");
    let original = fs::read(&meta_path).unwrap();
    fs::rename(dir.join("t001.json"), dir.join("missing-index")).unwrap();
    let gap = query().await.unwrap();
    assert_eq!(gap.selector_error, Some("baseline_expired"));
    assert!(gap.summary.is_none());
    let tagged = report(root, id, Some("start".into()), None).await.unwrap();
    assert_eq!(tagged.selector_error, Some("checkpoint_not_found"));
    let (partial, ()) =
        evidence::read_checkpoint_evidence(root, id, "start", false, |_| ()).unwrap();
    assert!(partial.partial);
    assert_eq!(fs::read(&meta_path).unwrap(), original);

    // A known discard, unlike a lost index, bridges the two verification anchors.
    let mut meta: storage::SessionMeta = serde_json::from_slice(&original).unwrap();
    meta.discarded.insert(1);
    fs::write(meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
    assert_eq!(query().await.unwrap().state, "compared");
}

async fn record_failure(root: &Path, status: &'static str, count: u64, name: &str) -> String {
    let identity = sha256_hex(name.as_bytes());
    let run = Recording::begin(root, Some("selectors"), "check", "bash", root)
        .await
        .expect("begin verification");
    let id = run.id().to_owned();
    run.finish(Observation {
        fingerprints: BTreeSet::from([identity.clone()]),
        status,
        tests: "ran",
        test_count: Some(count),
        outcomes: Default::default(),
        error_labels: vec![format!("test:error #{}", &identity[..12])],
    })
    .await
    .expect("finish verification");
    id
}

#[tokio::test]
async fn shorter_failed_runs_do_not_resolve_tests_that_may_not_have_run() {
    let dir = TestDir::new("delta-shorter-failed-run");
    let root = dir.path();
    let baseline = record_failure(root, "failed", 2, "failure-before").await;
    let current = record_failure(root, "failed", 1, "failure-after").await;
    let report = report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
        .await
        .expect("compare shorter failed run");
    assert_eq!(report.state, "incomplete");
    assert!(report.summary.is_none());
    assert_eq!(report.test_count_drop, Some(1));
}

#[tokio::test]
async fn equal_count_with_another_test_failure_does_not_prove_the_old_failure_ran() {
    let dir = TestDir::new("delta-equal-count-fail-fast");
    let root = dir.path();
    let baseline = record_failure(root, "failed", 2, "failure-before").await;
    let current = record_failure(root, "failed", 2, "failure-after").await;
    let report = report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
        .await
        .expect("compare failed runs with equal counts");
    assert_eq!(report.state, "incomplete");
    assert!(report.summary.is_none());
    assert_eq!(report.test_count_drop, None);
}

async fn capture_delta_log(
    root: &Path,
    command: &str,
    stdout: String,
    stderr: String,
    code: i32,
) -> String {
    let run = Recording::begin(root, Some("selectors"), command, "bash", root)
        .await
        .unwrap();
    let id = run.id().to_owned();
    let executed = agyrs_verify::prepare_executed_verify(
        command,
        agyrs_core::process::ExecOutput {
            stdout,
            stderr,
            exit_code: Some(code),
            timed_out: false,
            error: None,
        },
        10,
        4096,
    );
    run.finish(agyrs_verify::delta::observe(&executed, false))
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn unfiltered_delta_requires_the_failed_case_in_the_passing_run() {
    let dir = TestDir::new("delta-pass-identities");
    let root = dir.path();
    let mut wrongly_resolved = Vec::new();
    for (command, failure, pass, stderr, rerun) in [
        (
            "cargo test --test left",
            "running 1 test\ntest smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed",
            "running 1 test\ntest smoke ... ok\ntest result: ok. 1 passed; 0 failed",
            "Running tests/left.rs (target/debug/deps/left.exe)\n",
            "error: test failed, to rerun pass `--test left`",
        ),
        (
            "cargo test --lib",
            "running 1 test\ntest smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed",
            "running 1 test\ntest smoke ... ok\ntest result: ok. 1 passed; 0 failed",
            "Running unittests src/lib.rs (target/debug/deps/demo.exe)\n",
            "error: test failed, to rerun pass `--lib`",
        ),
        (
            "cargo test --doc",
            "running 1 test\ntest src/lib.rs - smoke (line 3) ... FAILED\ntest result: FAILED. 0 passed; 1 failed",
            "running 1 test\ntest src/lib.rs - smoke (line 7) ... ok\ntest result: ok. 1 passed; 0 failed",
            "Doc-tests demo\n",
            "error: doctest failed, to rerun pass `--doc`",
        ),
        (
            "cargo nextest run --show-progress none -P default --max-fail 2",
            "FAIL [ 0.01s] (1/1) demo smoke\nSummary [ 0.01s] 1 test run: 1 failed, 0 skipped",
            "PASS [ 0.02s] (1/1) demo smoke\nSummary [ 0.02s] 1 test run: 1 passed, 0 skipped",
            "",
            "",
        ),
        (
            "go test -v",
            "--- FAIL: Test_smoke (0.00s)\nFAIL\nFAIL\texample.org/demo\t0.01s",
            "--- PASS: Test_smoke (0.00s)\nPASS\nok  \texample.org/demo\t0.01s",
            "",
            "",
        ),
        (
            "go test -json",
            r#"{"Action":"fail","Package":"example.org/demo","Test":"Test_smoke"}"#,
            r#"{"Action":"pass","Package":"example.org/demo","Test":"Test_smoke"}"#,
            "",
            "",
        ),
    ] {
        let baseline =
            capture_delta_log(root, command, failure.into(), format!("{stderr}{rerun}"), 1).await;
        for replaced in [false, true] {
            let log = if replaced {
                pass.replace("smoke", "other")
            } else {
                pass.to_owned()
            };
            let current = capture_delta_log(root, command, log, stderr.into(), 0).await;
            let report = report_selected(
                root,
                Some("selectors"),
                None,
                Some(baseline.clone()),
                Some(current),
            )
            .await
            .unwrap();
            assert_eq!(report.test_count, Some(1), "{command}");
            if replaced {
                if report.state != "incomplete" || report.summary.is_some() {
                    wrongly_resolved.push(command);
                }
            } else {
                assert_eq!(report.summary.map(|s| s.resolved), Some(1), "{command}");
            }
        }
    }
    assert!(
        wrongly_resolved.is_empty(),
        "wrongly resolved: {wrongly_resolved:?}"
    );
}

#[tokio::test]
async fn unframed_libtest_output_cannot_certify_a_disappearing_test() {
    let dir = TestDir::new("delta-unframed");
    let root = dir.path();
    let target = "Running unittests src/lib.rs (target/debug/deps/demo.exe)\n";
    let failed = "running 1 test\ntest smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed";
    // A print! with no trailing newline can prefix the real result with another
    // runner's marker. Exactly one apparent libtest pass still fits the summary.
    let spoof = "running 1 test\ntest smoke ... ok\n=== RUN   test live ... ok\n\ntest result: ok. 1 passed; 0 failed";
    for command in [
        "cargo test --lib -- --nocapture",
        "bash -c 'cargo test --lib -- --no-capture'",
        "$env:RUST_TEST_NOCAPTURE = 1; cargo test --lib",
    ] {
        let rerun = format!("{target}error: test failed, to rerun pass `--lib`");
        capture_delta_log(root, command, failed.into(), rerun, 1).await;
        capture_delta_log(root, command, spoof.into(), target.into(), 0).await;
        let delta = report(root, Some("selectors"), None, None).await.unwrap();
        assert_eq!(delta.state, "incomplete", "{command}");
        assert!(delta.summary.is_none());
    }
}

#[tokio::test]
async fn cargo_unqualified_pass_needs_the_single_matching_package() {
    let dir = TestDir::new("delta-package-scope");
    let root = dir.path();
    let target = "Running unittests src/lib.rs (target/debug/deps/demo.exe)\n";
    for (command, expected) in [
        ("cargo test --workspace --lib", None),
        ("cargo test -p demo -p other --lib", None),
        ("cargo test -p demo --lib --{package=other,release}", None),
        ("cargo test -p demo --lib -rpother", None),
        ("cargo test -p other --lib", None),
        (
            "cargo test -p demo --lib && cargo test -p other --lib",
            None,
        ),
        ("cargo test -p demo --lib", Some(1)),
        ("cargo test --package=demo --lib", Some(1)),
        ("cargo --locked test -p demo --lib", Some(1)),
        (
            "cargo +stable --offline --color never --config net.offline=true test --package=demo --lib",
            Some(1),
        ),
        (r"cargo --locked test -p demo --pack\age=other --lib", None),
        (
            r"cargo --locked test -p demo --manifest-path='src\Cargo.toml' --lib",
            Some(1),
        ),
        ("cargo --locked test -p demo --workspace --lib", None),
        ("cargo +stable test -p demo --package=other --lib", None),
        (
            "cargo --locked test -p demo --lib && cargo test -p other",
            None,
        ),
    ] {
        let failed =
            "running 1 test\ntest smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed";
        let passed = "running 1 test\ntest smoke ... ok\ntest result: ok. 1 passed; 0 failed";
        let rerun = format!("{target}error: test failed, to rerun pass `-p demo --lib`");
        capture_delta_log(root, command, failed.into(), rerun, 1).await;
        capture_delta_log(root, command, passed.into(), target.into(), 0).await;
        let delta = report(root, Some("selectors"), None, None).await.unwrap();
        assert_eq!(delta.summary.map(|s| s.resolved), expected, "{command}");
        if expected.is_none() {
            assert_eq!(delta.state, "incomplete", "{command}");
        }
    }
}

#[tokio::test]
async fn pytest_failure_identity_does_not_depend_on_the_display_category() {
    let dir = TestDir::new("delta-pytest-category");
    let root = dir.path();
    let command = "pytest -q";
    let failure = "FAILED tests/test_ruff.py::test_rollback - AssertionError\n1 failed in 0.03s";
    capture_delta_log(root, command, failure.into(), String::new(), 1).await;
    capture_delta_log(root, command, "1 passed in 0.03s".into(), String::new(), 0).await;
    let delta = report(root, Some("selectors"), None, None).await.unwrap();
    assert_eq!(delta.state, "incomplete");
    assert!(delta.summary.is_none());
    Scope::new(root, Some("selectors"))
        .with_history(|session, mut history| {
            let base = &mut history.runs[0];
            base.fingerprint_version = 4;
            base.tests = "unknown".into();
            base.test_count = None;
            base.runner_test_failures = Some(BTreeSet::new());
            base.errors = BTreeSet::from([sha256_hex(b"test tests/test_ruff.py::test_rollback")]);
            for tests in ["ran", "unknown"] {
                history.runs[1].tests = tests.into();
                if tests == "unknown" {
                    history.runs[1].test_count = None;
                }
                let source = history.runs[1].source.as_deref();
                let report = compare(&history, session, source, None, None);
                assert_eq!(report.state, "incomplete", "{tests}");
                assert!(report.summary.is_none());
            }
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn generic_failures_fit_the_history_budget_without_duplicate_hashes() {
    let dir = TestDir::new("delta-many-pytest-failures");
    let root = dir.path();
    let mut log: String = (0..256)
        .map(|i| format!("FAILED tests/test_x.py::test_{i} - AssertionError\n"))
        .collect();
    log.push_str("256 failed in 0.03s\n");
    capture_delta_log(root, "pytest -q", log, String::new(), 1).await;
    Scope::new(root, Some("selectors"))
        .with_history(|_, history| {
            let run = &history.runs[0];
            assert_eq!(run.errors.len(), 256);
            assert!(serde_json::to_vec(run).unwrap().len() * MAX_HISTORY < MAX_STATE as usize);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn scoped_node_failures_fit_history_without_a_second_copy_of_each_identity() {
    let dir = TestDir::new("delta-nested-node-budget");
    let root = dir.path();
    let mut log = String::from("▶ outer\n");
    for i in 0..255 {
        log.push_str(&format!("  ✖ case{i} (1ms)\n"));
    }
    log.push_str("✖ outer (2ms)\nℹ tests 255\nℹ suites 1\nℹ pass 0\nℹ fail 255\n");
    capture_delta_log(root, "node --test", log, String::new(), 1).await;
    Scope::new(root, Some("selectors"))
        .with_history(|_, history| {
            let run = &history.runs[0];
            assert_eq!(run.errors.len(), 256);
            assert!(run.errors.iter().all(|id| run.is_test_failure(id)));
            assert!(serde_json::to_vec(run).unwrap().len() * MAX_HISTORY < MAX_STATE as usize);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn passing_large_suites_does_not_duplicate_failure_sets_in_history() {
    let dir = TestDir::new("delta-confirmation-budget");
    let root = dir.path();
    let command = "node --test";
    let log = |fail| {
        let (mark, passed, failed) = if fail {
            ("✖", 0, 256)
        } else {
            ("✔", 256, 0)
        };
        let mut text: String = (0..256)
            .map(|i| format!("{mark} case{i} (1ms)\n"))
            .collect();
        text.push_str(&format!("ℹ tests 256\nℹ pass {passed}\nℹ fail {failed}\n"));
        text
    };
    let first = capture_delta_log(root, command, log(true), String::new(), 1).await;
    for index in 1..MAX_HISTORY {
        let fail = index < 9;
        capture_delta_log(root, command, log(fail), String::new(), i32::from(fail)).await;
    }
    let delta = report(root, Some("selectors"), None, Some(first))
        .await
        .unwrap();
    assert_eq!(delta.summary.map(|s| s.resolved), Some(256));
}

#[tokio::test]
async fn go_package_build_failure_cannot_resolve_an_unreported_test_failure() {
    let dir = TestDir::new("delta-go-package-build-failure");
    let root = dir.path();
    let command = "go test -json ./...";
    let capture = |log: &'static str| async move {
        let run = Recording::begin(root, Some("selectors"), command, "bash", root)
            .await
            .expect("begin Go run");
        let id = run.id().to_owned();
        let executed = agyrs_verify::prepare_executed_verify(
            command,
            agyrs_core::process::ExecOutput {
                stdout: log.into(),
                stderr: String::new(),
                exit_code: Some(1),
                timed_out: false,
                error: None,
            },
            10,
            4096,
        );
        run.finish(agyrs_verify::delta::observe(&executed, false))
            .await
            .expect("finish Go run");
        id
    };
    let baseline = capture(concat!(
        r#"{"Action":"fail","Package":"example.org/left","Test":"TestLeft"}"#,
        "\n",
        r#"{"Action":"fail","Package":"example.org/left"}"#,
        "\n",
        r#"{"Action":"fail","Package":"example.org/right","Test":"TestRight"}"#,
        "\n",
        r#"{"Action":"fail","Package":"example.org/right"}"#,
    ))
    .await;
    let current = capture(concat!(
        r#"{"Action":"fail","Package":"example.org/left","Test":"TestLeft"}"#,
        "\n",
        r#"{"Action":"fail","Package":"example.org/left"}"#,
        "\n",
        r#"{"Action":"fail","Package":"example.org/right"}"#,
    ))
    .await;
    let report = report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
        .await
        .expect("compare Go package failures");
    assert_eq!(report.verify, "failed");
    assert_eq!(report.test_count, None);
    assert_eq!(report.state, "incomplete");
    assert!(report.summary.is_none());
}

#[tokio::test]
async fn an_existing_node_failure_does_not_hide_an_unrelated_compiler_fix() {
    let dir = TestDir::new("delta-node-and-compiler-errors");
    let root = dir.path();
    let node_error = sha256_hex(b"test node:smoke");
    let compiler_error = sha256_hex(b"error: missing type");
    let node_label = format!("test:error #{}", &node_error[..12]);
    let compiler_label = format!("compiler:error #{}", &compiler_error[..12]);

    let record_mixed = |fingerprints: BTreeSet<String>, labels: Vec<String>| async move {
        let run = Recording::begin(root, Some("selectors"), "check", "bash", root)
            .await
            .expect("begin mixed run");
        let id = run.id().to_owned();
        let mut outcomes = agyrs_verify::delta::TestOutcomes::default();
        outcomes.node_failed = true;
        run.finish(Observation {
            fingerprints,
            status: "failed",
            tests: "ran",
            test_count: Some(2),
            outcomes,
            error_labels: labels,
        })
        .await
        .expect("finish mixed run");
        id
    };
    let baseline = record_mixed(
        BTreeSet::from([node_error.clone(), compiler_error]),
        vec![node_label.clone(), compiler_label],
    )
    .await;
    let current = record_mixed(BTreeSet::from([node_error]), vec![node_label]).await;
    let report = report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
        .await
        .expect("compare mixed errors");
    assert_eq!(report.state, "compared");
    assert_eq!(report.summary.expect("summary").resolved, 1);
}

#[tokio::test]
async fn node_test_only_cannot_prove_a_removed_failure_ran_with_equal_counts() {
    let dir = TestDir::new("delta-node-test-only");
    let root = dir.path();
    let command = "node --test --test-only";
    let capture = |log: &'static str, exit_code| async move {
        let run = Recording::begin(root, Some("selectors"), command, "bash", root)
            .await
            .unwrap();
        let id = run.id().to_owned();
        let executed = agyrs_verify::prepare_executed_verify(
            command,
            agyrs_core::process::ExecOutput {
                stdout: log.into(),
                stderr: String::new(),
                exit_code: Some(exit_code),
                timed_out: false,
                error: None,
            },
            10,
            4096,
        );
        run.finish(agyrs_verify::delta::observe(&executed, false))
            .await
            .unwrap();
        id
    };
    let baseline = capture(
        "✖ smoke (1ms)\nℹ tests 1\nℹ pass 0\nℹ fail 1\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\n",
        1,
    )
    .await;
    let current = capture(
        "✔ selected_only (1ms)\nℹ tests 1\nℹ pass 1\nℹ fail 0\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\n",
        0,
    )
    .await;
    let report = report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
        .await
        .expect("compare test-only run");
    assert_eq!(report.state, "incomplete");
    assert!(report.summary.is_none());
    assert_eq!(report.test_count_drop, None);
}

#[test]
fn partial_test_selectors_cover_test_runners_and_cargo_options() {
    for command in [
        "go test -json -run TestFoo ./pkg",
        "go test -skip TestFoo ./pkg",
        "go test -skip=TestFoo ./pkg",
        "go -C ./pkg test -skip TestFoo",
        "go -C=./pkg test -skip=TestFoo",
        "C:/Go/bin/go.exe test -run=TestFoo ./pkg",
        "GOFLAGS='-run=TestFoo' go test -json ./pkg",
        "GOFLAGS='-run=TestFoo' go.exe test ./pkg",
        "$env:GOFLAGS='-run=TestFoo'; go test ./pkg",
        "$env:GOFLAGS='-run=TestFoo';go test ./pkg",
        "$env:GOFLAGS= '-run=TestFoo'; go test ./pkg",
        "$env:GOFLAGS ='-run=TestFoo'; go test ./pkg",
        "$env:GOFLAGS = '-run=TestFoo'; go test -json ./pkg",
        "$env:GOFLAGS += ' -run=TestFoo'; go test ./pkg",
        "$env:GOFLAGS += ' -skip=TestFoo'; go test ./pkg",
        "GOFLAGS='-skip=TestFoo' go test ./pkg",
        "GOFLAGS='-skip=TestFoo' go -C ./pkg test",
        "GOFLAGS='-test.run=TestFoo' go test ./pkg",
        "GOFLAGS='-skip=TestFoo' bash -c 'go test ./pkg'",
        "$env:GOFLAGS += ' -skip=TestFoo'; bash -c 'go test ./pkg'",
        "cargo test smoke",
        "\"C:/Program Files/Cargo/bin/cargo.EXE\" +stable test TestFoo",
        "cargo +stable test TestFoo",
        "cargo --locked test TestFoo",
        "cargo --color never test TestFoo",
        "cargo --config build.target=x86_64-pc-windows-msvc test TestFoo",
        "cargo +1.85.0 nextest run -E 'test(smoke)'",
        "cargo +stable nextest run --partition count:1/2",
        "cargo nextest run --partition=count:1/2",
        "cargo nextest run --filter-expr 'test(smoke)'",
        "cargo nextest run --run-ignored ignored-only",
        "cargo nextest run --run-ignored=ignored-only",
        "cargo nextest run --partition count:1/1 -E 'test(smoke)'",
        "cargo nextest run --status-level fail --partition count:1/2",
        "cargo nextest run --run-ignored all -E 'test(smoke)'",
        "cargo nextest run -Etest(smoke)",
        "cargo nextest run smoke",
        "cargo test -- --exact smoke",
        "cargo test -- --skip=Smoke",
        "cargo test -- --exclude-should-panic",
        "cargo nextest run -E 'test(smoke)'",
        "node --test --test-name-pattern smoke",
        "node --test --test-name-pattern=smoke",
        "node --test --test-skip-pattern Slow*",
        "node --test --test-skip-pattern=Slow*",
        "node --test --test-shard 1/3",
        "node --test --test-shard=1/3",
        "fish --command 'node --test --test-shard=1/3'",
        "fish --command='node --test --test-shard=1/3'",
        "Invoke-Pester -Test Smoke*",
        "Invoke-Pester -TestName Smoke*",
        "Invoke-Pester -TestN Smoke*",
        "Invoke-Pester -Full Smoke*",
        "Invoke-Pester -Ta Unit",
        "Invoke-Pester -ExcludeT Slow*",
        "Invoke-Pester -Pat tests/smoke.Tests.ps1",
        "Invoke-Pester -Tag Unit",
        "Invoke-Pester -FullNameFilter '*Smoke*'",
        "Invoke-Pester -Path tests/unit.Tests.ps1",
        "Invoke-Pester -TagFilter Unit",
        "Invoke-Pester -ExcludeTagFilter Slow*",
        "dotnet test --filter FullyQualifiedName~Smoke",
        "dotnet.exe test --filter=FullyQualifiedName~Smoke",
        "bash -c 'go test -run TestFoo ./pkg'",
        r#"pwsh -NoProfile -Command "Invoke-Pester -TestName Smoke*""#,
        r#"pwsh -CommandWithArgs "Invoke-Pester -TagFilter Unit""#,
        r#"pwsh -cwa "Invoke-Pester -TagFilter Unit""#,
        r#"cmd.exe /c "node --test --test-shard=1/3""#,
        "bash --norc -c 'go test -run TestFoo ./pkg'",
        "bash --rcfile bashrc -c 'go test -run TestFoo ./pkg'",
        "bash -lc 'go test -run TestFoo ./pkg'",
    ] {
        assert!(has_partial_test_selector(command), "{command}");
    }
    for command in [
        "go test ./pkg",
        "go -C ./pkg test ./pkg",
        "go test -count=1 ./pkg",
        "cargo test --lib",
        "cargo nextest run",
        "cargo test -- --nocapture",
        "cargo test -- --test-threads 1",
        "cargo nextest run --status-level fail",
        "cargo nextest run --retries 3",
        "cargo nextest run --store-dir target/nextest-store",
        "cargo nextest run --run-ignored all",
        "cargo nextest run --run-ignored=default",
        "cargo nextest run --partition count:1/1",
        "node --test-reporter spec",
        "node --test --test-shard=1/1",
        "Invoke-Pester -Timeout 10",
        "Invoke-Pester -Te Smoke*",
        "Invoke-Pester -F Smoke*",
        "Invoke-Pester -P tests/smoke.Tests.ps1",
        "GOFLAGS='-count=1' go test ./pkg",
        "bash -c 'cargo test -- --nocapture'",
        "cargo test -p mycrate",
        "cargo test --package=mycrate --features foo",
        "cargo test --target x86_64-pc-windows-msvc",
        "cargo test --test integration",
        "cargo test --include-ignored",
        "cargo +nightly test -Z unstable-options",
        "cargo test --out-dir target/test-binaries",
        "dotnet test -f net8.0",
    ] {
        assert!(!has_partial_test_selector(command), "{command}");
    }
}

#[tokio::test]
async fn selector_variants_cannot_report_replaced_test_failures_as_resolved() {
    for command in [
        "go test -skip TestFoo ./pkg",
        "go test --run=TestFoo ./pkg",
        "go test -test.skip=TestFoo ./pkg",
        "go -C ./pkg test -skip TestFoo",
        "go -C=./pkg test -skip=TestFoo",
        "$env:GOFLAGS = '-run=TestFoo'; go test -json ./pkg",
        "$env:GOFLAGS= '-run=TestFoo'; go test ./pkg",
        "$env:GOFLAGS ='-run=TestFoo'; go test ./pkg",
        "$env:GOFLAGS='-skip=TestFoo';go test ./pkg",
        "$env:GOFLAGS += ' -run=TestFoo'; go test ./pkg",
        "$env:GOFLAGS += ' -skip=TestFoo'; go test ./pkg",
        "GOFLAGS='-test.run=TestFoo' go test ./pkg",
        "GOFLAGS='-skip=TestFoo' go -C ./pkg test",
        "GOFLAGS='-skip=TestFoo' bash -c 'go test ./pkg'",
        "$env:GOFLAGS += ' -skip=TestFoo'; bash -c 'go test ./pkg'",
        "cargo test -- --exclude-should-panic",
        "cargo nextest run --run-ignored only",
        "cargo nextest run --run-ignored ignored-only",
        "cargo nextest run --run-ignored=ignored-only",
        "cargo +stable nextest run --partition count:1/2",
        "cargo nextest run --partition count:1/1 -E 'test(smoke)'",
        "cargo nextest run --status-level fail --partition count:1/2",
        "cargo nextest run --retries 3 -E 'test(smoke)'",
        "cargo nextest run --filter-expr 'test(smoke)'",
        "node --test --test-shard=1/2",
        "node --test --test-skip-pattern Slow*",
        "Invoke-Pester -Test Smoke*",
        "Invoke-Pester -Full Smoke*",
        "Invoke-Pester -TagFilter Unit",
        "Invoke-Pester -ExcludeTagFilter Slow*",
        "bash -c 'go test -skip TestFoo ./pkg'",
        "bash --norc -c 'go test -skip TestFoo ./pkg'",
        "bash --rcfile bashrc -c 'go test -skip TestFoo ./pkg'",
        "bash -lc 'go test -skip TestFoo ./pkg'",
        r#"pwsh -Command "Invoke-Pester -Full Smoke*""#,
        r#"pwsh -cwa "Invoke-Pester -TagFilter Unit""#,
        r#"cmd.exe /c "node --test --test-shard=1/2""#,
    ] {
        let dir = TestDir::new("delta-selector-replacement");
        let root = dir.path();
        let capture = |failed: bool| async move {
            let identity = sha256_hex(b"test case that disappeared");
            let run = Recording::begin(root, Some("selectors"), command, "bash", root)
                .await
                .expect("begin selected test run");
            let id = run.id().to_owned();
            let observation = Observation {
                fingerprints: failed.then(|| identity.clone()).into_iter().collect(),
                status: if failed { "failed" } else { "passed" },
                tests: "ran",
                test_count: Some(1),
                outcomes: Default::default(),
                error_labels: if failed {
                    vec![format!("test:error #{}", &identity[..12])]
                } else {
                    Vec::new()
                },
            };
            run.finish(observation)
                .await
                .expect("finish selected test run");
            id
        };
        let baseline = capture(true).await;
        let current = capture(false).await;
        let report = report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
            .await
            .expect("compare selected test runs");
        assert_eq!(report.state, "incomplete", "{command}");
        assert!(report.summary.is_none(), "{command}");
    }
}

#[tokio::test]
async fn pester_and_dotnet_failures_past_label_cap_remain_test_identities() {
    let dir = TestDir::new("delta-runner-failure-label-cap");
    let root = dir.path();
    for (command, failure_prefix, passing_summary, failing_summary) in [
        (
            "Invoke-Pester",
            "[-] Smoke",
            "Tests Passed: 1, Failed: 5, Skipped: 0, Pending: 0, Inconclusive: 0, NotRun: 0",
            "Tests Passed: 0, Failed: 6, Skipped: 0, Pending: 0, Inconclusive: 0, NotRun: 0",
        ),
        (
            "dotnet test",
            "Failed Smoke",
            "Passed!  - Failed: 5, Passed: 1, Skipped: 0, Total: 6, Duration: 1 s - demo.dll",
            "Failed!  - Failed: 6, Passed: 0, Skipped: 0, Total: 6, Duration: 1 s - demo.dll",
        ),
    ] {
        let capture = |count: usize, summary: &'static str, exit_code| async move {
            let mut log = String::new();
            for index in 0..5 {
                log.push_str(&format!("src/preexisting{index}.ts:1:1: TS123\n"));
            }
            for index in 0..count {
                if command.starts_with("dotnet test") {
                    log.push_str(&format!("{failure_prefix}Case{index} TS123.dll\n"));
                } else {
                    log.push_str(&format!("{failure_prefix}Case{index} TS123\n"));
                }
            }
            log.push_str(summary);
            log.push('\n');
            let run = Recording::begin(root, Some("selectors"), command, "bash", root)
                .await
                .expect("begin runner verification");
            let id = run.id().to_owned();
            let executed = agyrs_verify::prepare_executed_verify(
                command,
                agyrs_core::process::ExecOutput {
                    stdout: log,
                    stderr: String::new(),
                    exit_code: Some(exit_code),
                    timed_out: false,
                    error: None,
                },
                10,
                4096,
            );
            let observation = agyrs_verify::delta::observe(&executed, false);
            assert_eq!(observation.error_labels.len(), 5, "{command}");
            assert_eq!(
                observation.outcomes.runner_test_failures().len(),
                count,
                "{command}"
            );
            run.finish(observation)
                .await
                .expect("finish runner verification");
            id
        };
        let baseline = capture(6, failing_summary, 1).await;
        let current = capture(5, passing_summary, 1).await;
        let report = report_selected(
            root,
            Some("selectors"),
            None,
            Some(baseline.clone()),
            Some(current.clone()),
        )
        .await
        .expect("compare selected runner failures");
        assert_eq!(report.state, "incomplete", "{command}");
        assert!(report.summary.is_none(), "{command}");

        Scope::new(root, Some("selectors"))
            .with_history(|session, mut history| {
                let old = history
                    .runs
                    .iter_mut()
                    .find(|run| run.id == baseline)
                    .expect("baseline record");
                old.runner_test_failures = None;
                history.save(session)
            })
            .expect("remove new runner evidence to model old history");
        let legacy_report =
            report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
                .await
                .expect("compare old runner history");
        assert_eq!(legacy_report.state, "incomplete", "{command}");
        assert!(legacy_report.summary.is_none(), "{command}");
    }
}

#[tokio::test]
async fn cargo_toolchain_test_filter_cannot_prove_a_replaced_failure_ran() {
    let dir = TestDir::new("delta-cargo-toolchain-filter");
    let root = dir.path();
    let command = "cargo +stable test TestFoo";
    let capture = |case: &'static str, status: &'static str, exit_code| async move {
        let summary = if status == "FAILED" {
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out"
        } else {
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
        };
        let log = format!("test {case} ... {status}\n{summary}\n");
        let run = Recording::begin(root, Some("selectors"), command, "bash", root)
            .await
            .expect("begin Cargo verification");
        let id = run.id().to_owned();
        let executed = agyrs_verify::prepare_executed_verify(
            command,
            agyrs_core::process::ExecOutput {
                stdout: log,
                stderr: "error: test failed, to rerun pass `-p demo --lib`".into(),
                exit_code: Some(exit_code),
                timed_out: false,
                error: None,
            },
            10,
            4096,
        );
        run.finish(agyrs_verify::delta::observe(&executed, false))
            .await
            .expect("finish Cargo verification");
        id
    };
    let baseline = capture("TestFoo", "FAILED", 1).await;
    let current = capture("TestFoo2", "ok", 0).await;
    let current_report =
        report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
            .await
            .expect("compare Cargo filter");
    assert_eq!(current_report.state, "incomplete");
    assert!(current_report.summary.is_none());

    let scope = Scope::new(root, Some("selectors"));
    scope
        .with_history(|session, mut history| {
            history
                .runs
                .last_mut()
                .expect("current run")
                .partial_test_selector = None;
            history.save(session)
        })
        .expect("remove selector evidence to model old history");
    let legacy_report = report(root, Some("selectors"), None, None)
        .await
        .expect("compare old selector history");
    assert_eq!(legacy_report.state, "incomplete");
    assert!(legacy_report.summary.is_none());
}

#[tokio::test]
async fn node_failures_without_locations_remain_test_identities_past_label_cap() {
    let dir = TestDir::new("delta-node-identity-cap");
    let root = dir.path();
    let command = "node --test";
    let capture = |names: &'static [&'static str]| async move {
        let mut log = String::new();
        for name in names {
            log.push_str(&format!("✖ {name} (1ms)\n"));
        }
        log.push_str(&format!(
            "ℹ tests {}\nℹ pass 0\nℹ fail {}\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\n",
            names.len(),
            names.len()
        ));
        let run = Recording::begin(root, Some("selectors"), command, "bash", root)
            .await
            .expect("begin Node run");
        let id = run.id().to_owned();
        let executed = agyrs_verify::prepare_executed_verify(
            command,
            agyrs_core::process::ExecOutput {
                stdout: log,
                stderr: String::new(),
                exit_code: Some(1),
                timed_out: false,
                error: None,
            },
            10,
            4096,
        );
        run.finish(agyrs_verify::delta::observe(&executed, false))
            .await
            .expect("finish Node run");
        id
    };
    let baseline = capture(&["one", "two", "three", "four", "five", "six"]).await;
    let current = capture(&["one", "two", "three", "four", "five", "new"]).await;
    let report = report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
        .await
        .expect("compare Node identities");
    assert_eq!(report.state, "incomplete");
    assert!(report.summary.is_none());
}

#[tokio::test]
async fn inherited_go_filter_cannot_certify_a_fixed_test() {
    if !isolated_plugin_data::in_child_with_env(&[("GOFLAGS", "-count=1 -run=TestSmoke")]) {
        return;
    }
    let dir = TestDir::new("delta-inherited-go-flags");
    let root = dir.path();
    let command = "go test -json";
    let capture = |action, code| {
        capture_delta_log(
            root,
            command,
            format!(r#"{{"Action":"{action}","Package":"example.org/demo","Test":"TestSmoke"}}"#),
            String::new(),
            code,
        )
    };
    let before = capture("fail", 1).await;
    let after = capture("pass", 0).await;
    let report = report_selected(root, Some("selectors"), None, Some(before), Some(after))
        .await
        .unwrap();
    assert_eq!(report.state, "incomplete");
    assert!(report.summary.is_none());
    assert!(selector::native_has_partial_test_selector(
        "go.exe",
        &["test".into(), "-json".into()]
    ));
    assert!(selector::native_has_partial_test_selector(
        "bash",
        &["-c".into(), command.into()]
    ));
    assert!(has_partial_test_selector("pwsh -Command 'go test -json'"));
    assert!(has_partial_test_selector("GOFLAGS=$GOFLAGS go test"));
    assert!(has_partial_test_selector("GOFLAGS='-skip=TestFoo' go test"));
    assert!(!has_partial_test_selector("GOFLAGS='-count=1' go test"));
    assert!(!has_partial_test_selector("cargo test --lib"));
}

#[tokio::test]
async fn go_run_filter_cannot_prove_a_replaced_failure_ran() {
    let dir = TestDir::new("delta-go-run-filter");
    let root = dir.path();
    let command = "go test -json -run TestFoo ./pkg";
    let capture = |test: &'static str, action: &'static str, exit_code| async move {
        let log = format!(
            r#"{{"Action":"{action}","Package":"example.org/pkg","Test":"{test}"}}
{{"Action":"{action}","Package":"example.org/pkg"}}"#
        );
        let run = Recording::begin(root, Some("selectors"), command, "bash", root)
            .await
            .expect("begin Go run");
        let id = run.id().to_owned();
        let executed = agyrs_verify::prepare_executed_verify(
            command,
            agyrs_core::process::ExecOutput {
                stdout: log,
                stderr: String::new(),
                exit_code: Some(exit_code),
                timed_out: false,
                error: None,
            },
            10,
            4096,
        );
        run.finish(agyrs_verify::delta::observe(&executed, false))
            .await
            .expect("finish Go run");
        id
    };
    let baseline = capture("TestFoo", "fail", 1).await;
    let current = capture("TestFoo2", "pass", 0).await;
    let report = report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
        .await
        .expect("compare Go filter");
    assert_eq!(report.state, "incomplete");
    assert!(report.summary.is_none());
}

#[tokio::test]
async fn skipped_and_unreported_cases_cannot_clear_a_recorded_failure() {
    let dir = TestDir::new("delta-skips");
    let root = dir.path();
    let capture = |command: &'static str, log: &'static str, exit_code| async move {
        let run = Recording::begin(root, Some("selectors"), command, "bash", root)
            .await
            .unwrap();
        let id = run.id().to_owned();
        let executed = agyrs_verify::prepare_executed_verify(
            command,
            agyrs_core::process::ExecOutput {
                stdout: log.into(),
                stderr: String::new(),
                exit_code: Some(exit_code),
                timed_out: false,
                error: None,
            },
            10,
            4096,
        );
        run.finish(agyrs_verify::delta::observe(&executed, false))
            .await
            .unwrap();
        id
    };
    for (command, failure, skipped, opaque, fixed) in [
        (
            "cargo test",
            "test smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed\nerror: test failed, to rerun pass `-p demo --lib`",
            "test smoke ... ignored, pending\ntest live ... ok\ntest result: ok. 1 passed; 0 failed; 1 ignored",
            "i.\ntest result: ok. 1 passed; 0 failed; 1 ignored",
            "test smoke ... ok\ntest live ... ignored\ntest result: ok. 1 passed; 0 failed; 1 ignored",
        ),
        (
            "go test",
            "--- FAIL: TestSmoke (0.00s)\nFAIL\nFAIL\texample.org/deadbeef\t0.01s",
            "--- SKIP: TestSmoke (0.00s)\n--- PASS: TestLive (0.00s)\nPASS\nok  \texample.org/deadbeef\t0.01s",
            "ok  \texample.org/deadbeef\t(cached)",
            "--- PASS: TestSmoke (0.00s)\nPASS\nok  \texample.org/deadbeef\t0.01s\n--- SKIP: TestSmoke (0.00s)\nPASS\nok  \texample.org/cafebabe\t0.01s",
        ),
        (
            "cargo nextest run",
            "FAIL [ 0.01s] (1/1) demo smoke\n  stdout ───\n\n    test smoke ... FAILED\n    test result: FAILED. 0 passed; 1 failed\nSummary [ 0.01s] 1 test run: 1 failed, 0 skipped\nerror: test run failed",
            "SKIP [         ] (───) demo smoke\nPASS [ 0.01s] (1/1) demo live\nSummary [ 0.01s] 1 test run: 1 passed, 1 skipped",
            "PASS [ 0.01s] (1/1) demo live\nSummary [ 0.01s] 1 test run: 1 passed, 1 skipped",
            "SKIP [         ] (───) demo live\nPASS [ 0.01s] (1/1) demo smoke\nSummary [ 0.01s] 1 test run: 1 passed, 1 skipped",
        ),
    ] {
        let baseline = capture(command, failure, 1).await;
        for (log, state) in [
            (skipped, "skipped_tests"),
            (opaque, "incomplete"),
            (fixed, "compared"),
        ] {
            let current = capture(command, log, 0).await;
            let report = report_selected(
                root,
                Some("selectors"),
                None,
                Some(baseline.clone()),
                Some(current),
            )
            .await
            .unwrap();
            let expected = if command == "cargo test" {
                "incomplete"
            } else {
                state
            };
            assert_eq!(report.state, expected, "{command}: {log}");
            assert_eq!(report.verify, "passed");
            assert_eq!(report.tests, "ran");
            assert_eq!(
                report.summary.map(|s| s.resolved),
                (expected == "compared").then_some(1)
            );
        }
    }

    for (command, baseline_log, fail_fast_log) in [
        (
            "cargo test",
            "test smoke ... FAILED\ntest result: FAILED. 0 passed; 1 failed\nerror: test failed, to rerun pass \x60-p demo --lib\x60",
            "test new ... FAILED\ntest result: FAILED. 0 passed; 1 failed\nerror: test failed, to rerun pass \x60-p demo --lib\x60",
        ),
        (
            "go test -json -failfast",
            "{\"Action\":\"fail\",\"Package\":\"example.org/demo\",\"Test\":\"TestSmoke\"}\n{\"Action\":\"fail\",\"Package\":\"example.org/demo\"}",
            "{\"Action\":\"fail\",\"Package\":\"example.org/demo\",\"Test\":\"TestNew\"}\n{\"Action\":\"fail\",\"Package\":\"example.org/demo\"}",
        ),
        (
            "cargo nextest run",
            "FAIL [ 0.01s] (1/1) demo smoke\nSummary [ 0.01s] 1 test run: 1 failed, 0 skipped\nerror: test run failed",
            "FAIL [ 0.01s] (1/1) demo new\nSummary [ 0.01s] 1 test run: 1 failed, 0 skipped\nerror: test run failed",
        ),
    ] {
        let baseline = capture(command, baseline_log, 1).await;
        let current = capture(command, fail_fast_log, 1).await;
        let report = report_selected(root, Some("selectors"), None, Some(baseline), Some(current))
            .await
            .unwrap();
        assert_eq!(report.state, "incomplete", "{command}");
        assert!(report.summary.is_none());
        assert_eq!(report.test_count_drop, None);
    }

    // Dot prints the same failure identity twice for two files and uses the
    // same dot for both passing and skipped cases on the next run.
    let node = "node --test --test-reporter=dot";
    let both = "XX\n\nFailed tests:\n\n✖ smoke (1ms)\n✖ smoke (2ms)\n";
    let baseline = capture(node, both, 1).await;
    capture(node, ".X\n\nFailed tests:\n\n✖ smoke (1ms)\n", 1).await;
    let dot = report(root, Some("selectors"), None, Some(baseline))
        .await
        .unwrap();
    assert_eq!(dot.verify, "failed");
    assert_eq!(dot.tests, "unknown");
    assert_eq!(dot.state, "incomplete");
    assert!(dot.summary.is_none());

    let go = "go test -json -run TestFoo .";
    let failed = r#"{"Action":"fail","Package":"example.org/test","Test":"TestFoo"}"#;
    let baseline = capture(go, failed, 1).await;
    let empty = r#"{"Action":"output","Package":"example.org/test","Output":"ok  \texample.org/test\t0.022s [no tests to run]\n"}
{"Action":"pass","Package":"example.org/test"}"#;
    capture(go, empty, 0).await;
    let unmatched = report(root, Some("selectors"), None, Some(baseline))
        .await
        .unwrap();
    assert_eq!(unmatched.state, "0-test");
    assert_eq!(unmatched.test_count, Some(0));
    assert!(unmatched.summary.is_none());
}

#[tokio::test]
async fn legacy_current_cannot_prove_case_execution_but_compiler_fixes_still_compare() {
    let dir = TestDir::new("delta-legacy-skips");
    let root = dir.path();
    record(root, "failed", 1).await;
    record(root, "passed", 1).await;
    Scope::new(root, Some("selectors"))
        .with_history(|session, mut history| {
            history.runs[1].fingerprint_version = 2;
            history.runs[0].errors.insert(sha256_hex(b"test smoke"));
            history.runs[0].tests = "unknown".into();
            history.runs[0].error_labels = vec!["test:error #aaaaaaaaaaaa".into()];
            let source = history.runs[1].source.clone();
            for version in [agyrs_verify::delta::FINGERPRINT_VERSION, 2] {
                history.runs[0].fingerprint_version = version;
                let report = compare(&history, session, source.as_deref(), None, None);
                assert_eq!(report.state, "incomplete");
                assert!(report.summary.is_none());
            }
            history.runs[1].tests = "unknown".into();
            history.runs[0].errors = BTreeSet::from([sha256_hex(b"error[E0308]: mismatch")]);
            history.runs[0].error_labels = vec!["compiler:error #bbbbbbbbbbbb".into()];
            let fixed = compare(&history, session, source.as_deref(), None, None);
            assert_eq!(fixed.summary.unwrap().resolved, 1);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn legacy_fingerprints_preserve_counts_and_status_without_false_flakiness() {
    let dir = TestDir::new("delta-legacy");
    let root = dir.path();
    let before = record(root, "failed", 8).await;
    let current = record(root, "failed", 5).await;
    let scope = Scope::new(root, Some("selectors"));
    scope
        .with_history(|session, mut history| {
            let mut old = json!(history.runs[0]);
            let fields = old.as_object_mut().unwrap();
            fields.remove("fingerprint_version");
            fields.remove("error_labels");
            old["errors"] = json!([sha256_hex(b"error: timeout 123ms")]);
            history.runs[0] = serde_json::from_value(old).unwrap();
            history.runs[1]
                .errors
                .insert(sha256_hex(b"error: timeout <DUR>"));
            let source = history.runs[1].source.clone();
            let compare_runs = |history: &History| {
                compare(history, session, source.as_deref(), None, Some(&before))
            };
            let mixed = compare_runs(&history);
            assert_eq!(mixed.state, "incompatible_fingerprints");
            assert_eq!(mixed.baseline.as_ref(), Some(&before));
            assert_eq!(mixed.current.as_ref(), Some(&current));
            assert_eq!(mixed.verify, "failed");
            assert_eq!(mixed.tests, "ran");
            assert_eq!(mixed.test_count, Some(5));
            assert_eq!(mixed.test_count_drop, Some(3));
            assert!(mixed.summary.is_none());
            assert!(!mixed.flaky);

            // Legacy identities are also incompatible with current skip
            // evidence, even when the new run has no failures.
            let failed = std::mem::take(&mut history.runs[1].errors);
            history.runs[1].status = "passed".into();
            history.runs[1]
                .skipped_tests
                .insert(sha256_hex(b"test node:ignored"));
            let skipped = compare_runs(&history);
            assert_eq!(skipped.state, "incompatible_fingerprints");
            assert!(skipped.summary.is_none());
            history.runs[1].skipped_tests.clear();
            history.runs[1].status = "failed".into();
            history.runs[1].errors = failed;

            history.runs[0].status = "passed".into();
            history.runs[0].errors.clear();
            let changed = compare_runs(&history);
            assert!(changed.flaky);
            assert_eq!(changed.summary.unwrap().new, 1);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn recorded_labels_are_filtered_for_both_reports_and_retained_logs() {
    let dir = TestDir::new("delta-labels");
    let root = dir.path();
    let current = record(root, "failed", 1).await;
    Scope::new(root, Some("selectors"))
        .with_history(|session, mut history| {
            let labels = &mut history.runs[0].error_labels;
            labels.push("compiler:private/path #abcdef012345".into());
            labels.extend((0..7).map(|n| format!("lint:no-undef #{n:012x}")));
            history.save(session)
        })
        .unwrap();
    let direct = report(root, Some("selectors"), None, None).await.unwrap();
    let (linked, ()) = report_run_with_snapshot(root, "selectors", &current, |root| {
        (scan_workspace_files(root), ())
    });
    assert_eq!(direct.state, "first_run");
    assert_eq!(direct.error_labels.len(), 5);
    assert_eq!(direct.error_labels[0], "lint:no-undef #000000000000");
    assert_eq!(linked.unwrap().error_labels, direct.error_labels);
}

#[tokio::test]
async fn selector_errors_preserve_the_selected_run_and_never_substitute_a_baseline() {
    let dir = TestDir::new("delta-selectors");
    let root = dir.path();
    let mark = |label: &str| {
        crate::run_checkpoint(
            json!({"action": "mark", "label": label, "session_id": "selectors"}),
            root,
            agyrs_core::ToolRuntimeConfig {
                workspace_engine: Some(agyrs_core::workspace::WorkspaceEngine::global()),
                ..Default::default()
            },
        )
    };
    let unpinned = mark("unpinned").await;
    assert!(!unpinned.is_error, "{}", unpinned.text);
    let before = record(root, "passed", 8).await;
    let pinned = mark("pinned").await;
    assert!(!pinned.is_error, "{}", pinned.text);
    let current = record(root, "failed", 5).await;
    let later = record(root, "passed", 3).await;
    let select = |checkpoint: Option<&str>, baseline: Option<&str>| {
        report_selected(
            root,
            Some("selectors"),
            checkpoint.map(str::to_owned),
            baseline.map(str::to_owned),
            Some(current.clone()),
        )
    };
    for (checkpoint, baseline, error) in [
        (Some("not-expired"), None, "checkpoint_not_found"),
        (Some("t999"), None, "checkpoint_not_found"),
        (Some("last"), None, "checkpoint_not_found"),
        (
            Some("unpinned"),
            Some(before.as_str()),
            "checkpoint_unpinned",
        ),
        (Some("pinned"), Some("other"), "baseline_mismatch"),
        (None, Some("unknown"), "baseline_not_found"),
        (None, Some(later.as_str()), "baseline_not_found"),
    ] {
        let report = select(checkpoint, baseline).await.expect("unavailable");
        assert_eq!(report.state, "no_baseline", "{report:?}");
        assert_eq!(report.selector_error, Some(error));
        assert_eq!(report.current.as_ref(), Some(&current));
        assert_eq!(report.verify, "failed");
        assert_eq!(report.tests, "ran");
        assert_eq!(report.test_count, Some(5));
        assert_eq!(report.test_count_drop, None);
        assert!(report.baseline.is_none() && report.summary.is_none());
    }
    let matched = select(Some("pinned"), Some(&before)).await.expect("pinned");
    assert_eq!(matched.state, "compared");
    assert_eq!(matched.baseline.as_ref(), Some(&before));
    assert_eq!(matched.test_count_drop, Some(3));
    assert!(json!(matched).get("selector_error").is_none());

    let missing = report_selected(
        root,
        Some("selectors"),
        Some("not-expired".into()),
        Some(before),
        Some("unknown".into()),
    )
    .await
    .expect("unknown current");
    assert_eq!(missing.state, "current_not_found");
    assert!(missing.current.is_none());
    assert_eq!(missing.verify, "not_run");

    let latest = report(root, Some("selectors"), Some("missing".into()), None)
        .await
        .expect("latest");
    assert_eq!(latest.current, Some(later));
    assert_eq!(latest.verify, "passed");
    assert_eq!(latest.test_count, Some(3));
}

#[tokio::test]
async fn expiry_uses_the_retention_floor_and_distinguishes_the_baseline() {
    let dir = TestDir::new("delta-expiry");
    let root = dir.path();
    let before = record(root, "passed", 8).await;
    let current = record(root, "failed", 5).await;
    let scope = Scope::new(root, Some("selectors"));
    let mut history = scope
        .with_history(|_, history| Ok(history))
        .expect("read verification records");
    let mut session = Session::default();
    session.expire_through_in_memory(2);
    session.latest = session.floor;
    history.runs[1].anchor = session.latest;
    for (target, state, reason) in [
        ("initial", "expired", "checkpoint_expired"),
        ("last", "expired", "checkpoint_expired"),
        ("t000", "expired", "checkpoint_expired"),
        ("t001", "expired", "checkpoint_expired"),
        ("t002", "no_baseline", "checkpoint_not_found"),
        ("expired", "no_baseline", "checkpoint_not_found"),
    ] {
        let error = history
            .select_baseline(&session, &scope.root, Some(target), None)
            .expect_err("unavailable checkpoint");
        let report = error.report(history.runs.last());
        assert_eq!(report.state, state, "{target}");
        assert_eq!(report.selector_error, Some(reason));
        assert_eq!(report.current.as_ref(), Some(&current));
        assert_eq!(report.verify, "failed");
    }
    let source = history.runs[1].source.as_deref();
    let expired = compare(&history, &session, source, None, Some(&before));
    assert_eq!(expired.state, "expired");
    assert_eq!(expired.selector_error, Some("baseline_expired"));
    assert_eq!(expired.current.as_ref(), Some(&current));
    assert!(expired.summary.is_none());
}
