use super::*;
use crate::SearchQueryType;
use crate::tests::TempWorkspace;

#[test]
fn readonly_git_line_limits_preserve_range_and_reflog_patches() {
    for (query, line_oriented) in [
        ("for-each-ref --format=%(refname)", true),
        ("name-rev --all", true),
        ("cherry main", true),
        ("count-objects -v", true),
        ("reflog list", true),
        ("reflog -n3", true),
        ("reflog show -p", false),
        ("reflog show --unified=2", false),
        ("range-diff main...HEAD", false),
        ("range-diff --no-patch main...HEAD", true),
        ("range-diff -s -p main...HEAD", false),
        ("range-diff --stat main...HEAD", true),
        ("range-diff --stat --patch main...HEAD", false),
    ] {
        let args = validate_readonly_git_args(query).expect("read-only query");
        assert_eq!(
            is_line_oriented_git_command(&args),
            line_oriented,
            "{query}"
        );
    }
}

#[tokio::test]
async fn readonly_git_reports_missing_reflog_and_honors_explicit_line_budget() {
    let ws = TempWorkspace::new("git-readonly-refs");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&ws.root)
        .status();
    if let Err(err) = &init
        && err.kind() == std::io::ErrorKind::NotFound
        && !agyrs_core::env_flags::env_var_is_truthy("CI")
        && !agyrs_core::env_flags::env_var_is_truthy("AGYRS_REQUIRE_ENV_TESTS")
    {
        eprintln!("[SKIP] git not found in PATH");
        return;
    }
    assert!(init.expect("git init").success());
    let budget = QueryBudget::from_timeout_secs(10);
    let missing = SearchQuery::new(SearchQueryType::Git, "reflog exists refs/heads/missing");
    let result = run_git_query(&missing, &ws.root, &budget)
        .await
        .expect("missing reflog");
    assert_eq!(result.text, "(no reflog)");
    assert!(result.coverage.complete());
    let mut count = SearchQuery::new(SearchQueryType::Git, "count-objects -v");
    count.max_results_explicit = true;
    count.max_results = 1;
    let result = run_git_query(&count, &ws.root, &budget)
        .await
        .expect("object count");
    assert!(
        result.text.contains("[truncated: showed 1 of"),
        "{}",
        result.text
    );
    assert!(result.coverage.scan_complete());
    assert_eq!(
        result.coverage.metadata()["reasons"],
        serde_json::json!(["max_results"])
    );
}
