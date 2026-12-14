use super::*;
use crate::tests::TestDir;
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
    })
    .await
    .expect("finish verification");
    id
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
