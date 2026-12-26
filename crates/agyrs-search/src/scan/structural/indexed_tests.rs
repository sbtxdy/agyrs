use super::{IndexedTextSearchParams, snapshot, try_indexed};
use crate::ast::AstCaches;
use crate::parse::types::{OutputMode, QueryBudget, SearchQuery, SearchQueryType};
use crate::runner::execute_indexed_batch;
use crate::scan::structural::{Scan, compile, scan_files};
use crate::tests::TempWorkspace;
use agyrs_core::encoding::RequestedEncoding;
use agyrs_core::structural::read_structural_file;
use agyrs_core::workspace::{FileFingerprint, WorkspaceEngine};
use agyrs_outline::TreeSitterAstAnalyzer;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[test]
fn ast_batch_rechecks_stale_postings_and_verdicts_before_watcher_delivery() {
    let ws = TempWorkspace::new("structural-snapshot");
    let rewrite = |name, text| {
        let path = ws.write_file(name, text);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        FileFingerprint::from_path(&path).unwrap()
    };
    let first = rewrite("a.js", "absent(1);\n");
    let last = rewrite("b.js", "needle(2);\n");
    ws.write_file("unrelated.rs", "ignored(\n");
    let engine = WorkspaceEngine::new_default();
    let repo = engine.get_or_create_repo(&ws.root);
    let mut query = SearchQuery::new(SearchQueryType::Ast, "needle($X)");
    query.language = Some("js".into());
    let caches = AstCaches::default();
    let budget = QueryBudget::from_timeout_secs(10);
    let jobs = vec![(
        0,
        "ast".into(),
        query.clone(),
        ws.root.clone(),
        ws.root.metadata().unwrap(),
    )];
    let (results, deferred) = execute_indexed_batch(
        jobs.clone(),
        &ws.root,
        &budget,
        &TreeSitterAstAnalyzer,
        &caches,
        &engine,
    );
    assert!(deferred.is_empty());
    assert_eq!(results.len(), 1);
    assert!(results[0].1.text.contains("b.js"));
    let params = IndexedTextSearchParams {
        query: &query,
        search_root: &ws.root,
        base_cwd: &ws.root,
        budget: &budget,
        ast_analyzer: &TreeSitterAstAnalyzer,
        ast_caches: &caches,
        engine: &engine,
        pre_synced_repo: Some(&repo),
        pre_sub_prefix: Some(""),
        shared_revs: None,
    };
    let pattern = compile(&query, &TreeSitterAstAnalyzer).unwrap();
    let mut scope = snapshot(&params, &[pattern.required_literal()]).unwrap();
    assert_eq!(scope.targets.len(), 2);
    assert_eq!(scope.targets[0].snapshot.as_ref().unwrap().candidates, 0);
    let selected = scope.targets[1].snapshot.as_ref().unwrap();
    assert_eq!(selected.candidates, 1);
    {
        let state = repo.read_state();
        let file = state
            .files
            .iter()
            .find(|file| file.rel_posix == "b.js")
            .unwrap();
        assert!(Arc::ptr_eq(file.text.as_ref().unwrap(), &selected.text));
        assert_eq!(
            (file.fingerprint, file.stamp),
            (selected.fingerprint, selected.stamp)
        );
        assert!(state.covers_search_content("", Some("js")));
    }
    let (text, fingerprint, stamp) =
        read_structural_file(&ws.root.join("b.js"), 1024, RequestedEncoding::Auto).unwrap();
    assert_eq!(text, selected.text.as_ref());
    assert_eq!((fingerprint, stamp), (selected.fingerprint, selected.stamp));
    // Pin the old scope to reproduce a delayed watcher deterministically.
    // Both files retain their size and mtime, and both change candidate class.
    assert_eq!(rewrite("a.js", "needle(3);\n"), first);
    assert_eq!(rewrite("b.js", "absent(2(;\n"), last);
    let check_changes = |scope: &super::Scope| {
        let mut scan = Scan::new(&query, "ast".into(), pattern.as_ref(), scope);
        scan_files(std::slice::from_mut(&mut scan), &budget, scope).unwrap();
        let new = scan.finish().unwrap();
        assert!(
            new.text.contains("a.js") && new.text.contains("b.js: AST source syntax error"),
            "{}",
            new.text
        );
        assert!(!new.coverage.scan_complete());
    };
    check_changes(&scope);

    // Emulate two writes in one Windows tick even on high-resolution hosts.
    // Retain the old postings and text but make the metadata probe match.
    for target in &mut scope.targets {
        let old = target.snapshot.as_mut().unwrap();
        let (fp, stamp) =
            agyrs_core::workspace::FileChangeStamp::probe_regular_file(&target.file.abs)
                .expect("probe current file");
        assert_eq!(fp, old.fingerprint);
        old.stamp = stamp;
    }
    check_changes(&scope);
    // An old non-candidate can itself become corrupt, and the prior invalid
    // verdict for the other path must not survive the same-size repair.
    assert_eq!(rewrite("a.js", "absent(3(;\n"), first);
    assert_eq!(rewrite("b.js", "needle(4);\n"), last);
    let next = try_indexed(&params, &jobs).unwrap().pop().unwrap().1;
    assert!(
        next.text.contains("a.js: AST source syntax error"),
        "{}",
        next.text
    );
    assert!(next.text.contains(r#""text":"4""#), "{}", next.text);
    assert!(!next.coverage.scan_complete());
}

#[test]
fn ast_indexed_group_keeps_each_posting_limit_and_error_separate() {
    let ws = TempWorkspace::new("structural-group");
    ws.write_file("a.js", "first(1); first(2);\n");
    ws.write_file("b.js", "second(3);\n");
    ws.write_file("c.js", "unrelated(\n");
    let jobs = [
        ("first($X)", OutputMode::Content),
        ("broken(", OutputMode::Content),
        ("second($Y)", OutputMode::Count),
        ("absent($Z)", OutputMode::Summary),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (pattern, mode))| {
        let mut query = SearchQuery::new(SearchQueryType::Ast, pattern);
        query.language = Some("js".into());
        query.output_mode = mode;
        query.max_results = 1;
        (
            index,
            format!("ast-{index}"),
            query,
            ws.root.clone(),
            ws.root.metadata().unwrap(),
        )
    })
    .collect();
    let (mut results, deferred) = execute_indexed_batch(
        jobs,
        &ws.root,
        &QueryBudget::from_timeout_secs(10),
        &TreeSitterAstAnalyzer,
        &AstCaches::default(),
        &WorkspaceEngine::new_default(),
    );
    assert!(deferred.is_empty());
    results.sort_by_key(|(index, _)| *index);
    assert_eq!(results.len(), 4);
    let first = &results[0].1;
    assert!(
        first.text.contains("a.js") && !first.text.contains("c.js"),
        "{}",
        first.text
    );
    assert!(results[1].1.is_error);
    let second = &results[2].1;
    assert!(
        second.text.contains("b.js: 1 matches") && !second.text.contains("a.js"),
        "{}",
        second.text
    );
    for (_, result) in &results[2..] {
        assert!(!result.is_error && !result.coverage.scan_complete());
        assert!(
            result.text.contains("c.js: AST source syntax error"),
            "{}",
            result.text
        );
    }
}

#[test]
fn ast_index_preserves_cold_eligibility_and_cancellation() {
    let ws = TempWorkspace::new("structural-eligibility");
    ws.write_file("a.psm1", "Write-Host $value\n");
    let engine = WorkspaceEngine::new_default();
    let caches = AstCaches::default();
    let mut query = SearchQuery::new(SearchQueryType::Ast, "Write-Host $X");
    query.language = Some("ps1".into());
    let batch = |query: SearchQuery, budget: QueryBudget| {
        execute_indexed_batch(
            vec![(
                0,
                "ast".into(),
                query,
                ws.root.clone(),
                ws.root.metadata().unwrap(),
            )],
            &ws.root,
            &budget,
            &TreeSitterAstAnalyzer,
            &caches,
            &engine,
        )
    };
    let budget = QueryBudget::from_timeout_secs(10);
    for i in 0..3 {
        let mut cold = query.clone();
        match i {
            0 => cold.include_ignored = true,
            1 => cold.glob = Some(".hidden/*.ps1".into()),
            _ => cold.encoding = RequestedEncoding::Gbk,
        }
        assert_eq!(batch(cold, budget.clone()).1.len(), 1);
    }
    let (results, deferred) = batch(query.clone(), budget.clone());
    assert!(deferred.is_empty());
    assert!(
        results[0].1.text.contains("a.psm1"),
        "{}",
        results[0].1.text
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    let (cancelled, _) = batch(query, budget.with_cancel(Some(cancel)));
    assert!(cancelled[0].1.is_error && cancelled[0].1.text.contains("cancelled"));
}
