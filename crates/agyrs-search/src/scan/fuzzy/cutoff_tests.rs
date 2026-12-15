use super::*;
use crate::scan::indexed_fuzzy::try_run_indexed_fuzzy;
use crate::tests::TempWorkspace;
use crate::{SearchQuery, SearchQueryType};
use agyrs_core::workspace::WorkspaceEngine;
use serde_json::json;

#[test]
fn fuzzy_cutoff_matches_cold_and_indexed_and_distinguishes_result_limits() {
    check_cutoff(
        &[
            "foo.rs",
            "foobar.rs",
            "make_foo.rs",
            "seafood.rs",
            "fxxoxxo.rs",
        ],
        &[
            (2, "foo.rs\nfoobar.rs", "max_results"),
            (3, "foo.rs\nfoobar.rs\nmake_foo.rs", "fuzzy_score_cutoff"),
            (10, "foo.rs\nfoobar.rs\nmake_foo.rs", "fuzzy_score_cutoff"),
        ],
    );
}

#[test]
fn qualifying_directory_hits_survive_low_quality_basename_matches() {
    // Both weak basename matches rank above foo/mod.rs before the cutoff.
    // With a limit of two, the old global heap discarded that path entirely.
    check_cutoff(
        &["foo.rs", "seafood.rs", "fxxoxxo.rs", "foo/mod.rs"],
        &[
            (1, "foo.rs", "max_results"),
            (2, "foo.rs\nfoo/mod.rs", "fuzzy_score_cutoff"),
            (10, "foo.rs\nfoo/mod.rs", "fuzzy_score_cutoff"),
        ],
    );
}

fn check_cutoff(paths: &[&str], cases: &[(usize, &str, &str)]) {
    let ws = TempWorkspace::new("fuzzy-cutoff");
    for path in paths {
        ws.write_file(path, "");
    }
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&ws.root);
    repo.sync_if_needed(false);
    let budget = QueryBudget::from_timeout_secs(10);
    let meta = ws.root.metadata().expect("workspace metadata");
    for &(limit, expected, reason) in cases {
        let mut query = SearchQuery::new(SearchQueryType::Fuzzy, "foo");
        query.max_results = limit;
        let warm = try_run_indexed_fuzzy(
            &query,
            &ws.root,
            &ws.root,
            &budget,
            &engine,
            Some(&repo),
            Some(""),
        )
        .expect("indexed path")
        .expect("warm query");
        let cold = FuzzyFileSearch {
            pattern: &query.pattern,
            path: None,
            include_ignored: false,
            max_depth: None,
            max_results: limit,
        }
        .run_with_resolved(&FuzzyResolveOptions {
            base_cwd: &ws.root,
            root: &ws.root,
            meta: &meta,
            glob: None,
            file_type: None,
            exclude_tests: false,
            max_line_chars: query.max_line_chars,
            budget: &budget,
        })
        .expect("cold query");
        assert_eq!(cold, warm);
        assert_eq!(warm.text, expected);
        assert!(warm.coverage.scan_complete());
        assert_eq!(warm.coverage.metadata()["reasons"], json!([reason]));
    }
}

#[test]
fn fuzzy_cutoff_uses_the_global_winner_and_retains_weak_only_matches() {
    let terms = parse_fuzzy_terms("foo").expect("terms");
    let mut paths: Vec<_> = (0..1100).map(|n| format!("pkg{n}/fxxoxxo.rs")).collect();
    let render = |paths: &[String]| {
        let top = collect_fuzzy_matches(paths, &str::to_owned, &terms, 11);
        finish_fuzzy_matches(
            top,
            &terms,
            10,
            DEFAULT_MAX_LINE_CHARS,
            &WalkResult::default(),
        )
    };
    let weak = render(&paths);
    assert_eq!(weak.text.lines().count(), 10);
    assert!(weak.text.contains("fxxoxxo.rs"));
    paths.push("foo.rs".into());
    let strong = render(&paths);
    assert_eq!(strong.text, "foo.rs");
    paths.reverse();
    assert_eq!(render(&paths), strong);
    paths.push("foo/mod.rs".into());
    let mixed = render(&paths);
    assert_eq!(mixed.text, "foo.rs\nfoo/mod.rs");
    assert_eq!(
        mixed.coverage.metadata()["reasons"],
        json!(["fuzzy_score_cutoff"])
    );
    paths.reverse();
    assert_eq!(render(&paths), mixed);
}
