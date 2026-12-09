//! Regression tests for glob `!dir/` exclusion, `case_sensitive: false`, `file_type`,
//! `omitted dirs` path-base alignment, and `max_depth` traversal limits.

use super::TempWorkspace;
use crate::{
    BatchSearchRequest, GlobKind, MAX_MAX_DEPTH, MIN_MAX_DEPTH, SearchQuery, SearchQueryType,
    run_batch_search, run_batch_search_request,
};
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer, ToolRuntimeConfig};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn glob_trailing_slash_negation_excludes_dirs_and_subtrees() {
    let ws = TempWorkspace::new("glob-dir-negation");
    ws.write_file("tests/stress.mjs", "console.log(1);\n");
    ws.write_file("tests/fixtures/sample.rs", "fn sample() {}\n");
    ws.write_file("crates/agyrs-edits/src/lib.rs", "pub fn edit() {}\n");
    ws.write_file("crates/agyrs-edits/tests/e2e.rs", "fn e2e() {}\n");
    ws.write_file("crates/agyrs-search/src/lib.rs", "pub fn search() {}\n");
    ws.write_file("crates/agyrs-search/tests/unit.rs", "fn unit() {}\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**/*", "kind": "directory", "glob": "!tests/" },
                { "type": "glob", "pattern": "**,!tests/", "kind": "directory" },
                { "type": "glob", "pattern": "**/*", "kind": "all", "glob": "!tests/" },
                { "type": "glob", "pattern": "**/*", "kind": "all", "glob": "!crates/agyrs-edits/" },
                { "type": "glob", "pattern": "crates/*/,!crates/agyrs-edits/", "kind": "directory" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let q1_start = out.text.find("## Query 1 ").expect("q1");
    let q2_start = out.text.find("## Query 2 ").expect("q2");
    let q3_start = out.text.find("## Query 3 ").expect("q3");
    let q4_start = out.text.find("## Query 4 ").expect("q4");
    let q5_start = out.text.find("## Query 5 ").expect("q5");
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..q4_start];
    let q4 = &out.text[q4_start..q5_start];
    let q5 = &out.text[q5_start..];

    for (label, section) in [("q1", q1), ("q2", q2)] {
        assert!(section.contains("crates/\n"), "{label}:\n{section}");
        assert!(
            section.contains("crates/agyrs-edits/\n"),
            "{label}:\n{section}"
        );
        assert!(
            section.contains("crates/agyrs-edits/src/"),
            "{label}:\n{section}"
        );
        assert!(
            section.contains("crates/agyrs-search/src/"),
            "{label}:\n{section}"
        );
        assert!(
            !section.contains("\ntests/"),
            "{label} leaked tests/:\n{section}"
        );
        assert!(
            !section.contains("tests/fixtures"),
            "{label} leaked tests/fixtures:\n{section}"
        );
        assert!(
            !section.contains("crates/agyrs-edits/tests"),
            "{label} leaked nested tests:\n{section}"
        );
        assert!(
            !section.contains("crates/agyrs-search/tests"),
            "{label} leaked nested tests:\n{section}"
        );
    }

    assert!(q3.contains("crates/agyrs-edits/src/lib.rs"), "q3:\n{q3}");
    assert!(!q3.contains("\ntests/"), "q3 leaked tests/:\n{q3}");
    assert!(!q3.contains("stress.mjs"), "q3 leaked tests file:\n{q3}");
    assert!(!q3.contains("e2e.rs"), "q3 leaked nested tests file:\n{q3}");

    assert!(q4.contains("crates/\n"), "q4:\n{q4}");
    assert!(q4.contains("crates/agyrs-search/src/lib.rs"), "q4:\n{q4}");
    assert!(
        !q4.contains("crates/agyrs-edits"),
        "q4 leaked crates/agyrs-edits:\n{q4}"
    );

    let q5_body = q5.split_once('\n').map_or("", |(_, body)| body);
    assert!(q5_body.contains("crates/agyrs-search/"), "q5:\n{q5}");
    assert!(!q5_body.contains("crates/agyrs-edits"), "q5:\n{q5}");
    assert!(!q5_body.contains("crates/agyrs-search/src/"), "q5:\n{q5}");

    // Positive trailing-slash `glob` filter on `kind: "directory"` must also match the dir itself.
    let extra_pos = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**", "kind": "directory", "glob": "crates/" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    assert!(!extra_pos.is_error, "{}", extra_pos.text);
    assert!(
        extra_pos.text.contains("\ncrates/\n") || extra_pos.text.ends_with("\ncrates/"),
        "positive extra glob 'crates/' should match crates/ itself:\n{}",
        extra_pos.text
    );
}

#[tokio::test]
async fn glob_case_insensitive_and_file_type_support() {
    let ws = TempWorkspace::new("glob-case-ft");
    ws.write_file("README.md", "# root readme\n");
    ws.write_file("docs/SubReadme.MD", "# sub readme\n");
    ws.write_file("src/lib.rs", "pub fn lib() {}\n");
    ws.write_file("src/app.ts", "export const app = 1;\n");
    ws.write_file("src/nested/mod.rs", "pub fn nested() {}\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "*readme*", "case_sensitive": false },
                { "type": "glob", "pattern": "*readme*", "case_sensitive": true },
                { "type": "glob", "pattern": "**/*", "glob": "*readme*", "case_sensitive": false },
                { "type": "glob", "pattern": "**/*", "file_type": "rs" },
                { "type": "glob", "pattern": "**/*", "kind": "all", "file_type": "rs" },
                { "type": "glob", "pattern": "*readme*", "case_sensitive": false, "file_type": "md" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let q1_start = out.text.find("## Query 1 ").expect("q1");
    let q2_start = out.text.find("## Query 2 ").expect("q2");
    let q3_start = out.text.find("## Query 3 ").expect("q3");
    let q4_start = out.text.find("## Query 4 ").expect("q4");
    let q5_start = out.text.find("## Query 5 ").expect("q5");
    let q6_start = out.text.find("## Query 6 ").expect("q6");
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..q4_start];
    let q4 = &out.text[q4_start..q5_start];
    let q5 = &out.text[q5_start..q6_start];
    let q6 = &out.text[q6_start..];

    assert!(
        q1.contains("README.md") && q1.contains("docs/SubReadme.MD"),
        "q1:\n{q1}"
    );
    assert!(q2.contains("(no files matched)"), "q2:\n{q2}");
    assert!(
        q3.contains("README.md") && q3.contains("docs/SubReadme.MD"),
        "q3:\n{q3}"
    );

    assert!(
        q4.contains("src/lib.rs") && q4.contains("src/nested/mod.rs"),
        "q4:\n{q4}"
    );
    assert!(
        !q4.contains("README.md") && !q4.contains("app.ts"),
        "q4:\n{q4}"
    );

    assert!(
        q5.contains("docs/") && q5.contains("src/") && q5.contains("src/nested/"),
        "q5 should retain directories for kind=all:\n{q5}"
    );
    assert!(
        q5.contains("src/lib.rs") && q5.contains("src/nested/mod.rs"),
        "q5:\n{q5}"
    );
    assert!(
        !q5.contains("README.md") && !q5.contains("app.ts"),
        "q5:\n{q5}"
    );

    assert!(
        q6.contains("README.md") && q6.contains("docs/SubReadme.MD"),
        "q6:\n{q6}"
    );

    let errs = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**/*", "kind": "directory", "file_type": "rs" },
                { "type": "glob", "pattern": "**/*", "file_type": 123 },
                { "type": "glob", "pattern": "**/*", "file_type": "bad/type" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(
        errs.is_error,
        "expected all validation queries to fail:\n{}",
        errs.text
    );
    assert!(
        errs.text
            .contains("file_type is not supported with kind: \"directory\""),
        "{}",
        errs.text
    );
    assert!(
        errs.text.contains("file_type must be a string"),
        "{}",
        errs.text
    );
    assert!(errs.text.contains("Unsupported file_type"), "{}", errs.text);

    let mut typed_bad = SearchQuery::new(SearchQueryType::Glob, "**/*");
    typed_bad.kind = GlobKind::Directory;
    typed_bad.file_type = Some("rs".to_string());
    let typed_out = run_batch_search_request(
        BatchSearchRequest {
            queries: vec![typed_bad],
            max_chars: None,
        },
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(typed_out.is_error);
    assert!(
        typed_out
            .text
            .contains("file_type is not supported with kind: \"directory\""),
        "{}",
        typed_out.text
    );
}

#[tokio::test]
async fn omitted_dirs_uses_base_cwd_relative_paths_with_path_prefix() {
    let ws = TempWorkspace::new("omitted-dirs-base");
    ws.write_file("crates/agy-alpha/src/a.rs", "const HIT: usize = 1;\n");
    ws.write_file("crates/agyrs-edits/src/e1.rs", "const HIT: usize = 2;\n");
    ws.write_file("crates/agyrs-edits/src/e2.rs", "const HIT: usize = 3;\n");
    ws.write_file("crates/agyrs-search/src/s1.rs", "const HIT: usize = 4;\n");
    ws.write_file("crates/root.rs", "const HIT: usize = 5;\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**/*.rs", "path": "crates", "max_results": 1 },
                { "type": "glob", "pattern": "**/*", "kind": "directory", "path": "crates", "max_results": 1 },
                { "type": "text", "pattern": "HIT", "path": "crates", "output_mode": "files_with_matches", "max_results": 1 },
                { "type": "text", "pattern": "HIT", "path": "crates", "output_mode": "count", "max_results": 1 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let q1_start = out.text.find("## Query 1 ").expect("q1");
    let q2_start = out.text.find("## Query 2 ").expect("q2");
    let q3_start = out.text.find("## Query 3 ").expect("q3");
    let q4_start = out.text.find("## Query 4 ").expect("q4");
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..q4_start];
    let q4 = &out.text[q4_start..];

    for (label, section) in [("glob-file", q1), ("text-files", q3), ("text-count", q4)] {
        assert!(
            section.contains("crates/agyrs-edits/ (2)"),
            "{label} missing prefixed omitted dir:\n{section}"
        );
        assert!(
            section.contains("crates/agyrs-search/ (1)"),
            "{label} missing prefixed omitted dir:\n{section}"
        );
        assert!(
            section.contains("crates/ (1)"),
            "{label} missing root bucket with prefix:\n{section}"
        );
        assert!(
            !section.contains("omitted dirs: agyrs-edits/"),
            "{label} leaked unprefixed omitted dir:\n{section}"
        );
    }

    assert!(
        q2.contains("crates/agyrs-edits/ (2)") && q2.contains("crates/agyrs-search/ (2)"),
        "glob-dir missing prefixed omitted dirs:\n{q2}"
    );
    assert!(
        !q2.contains("omitted dirs: agyrs-edits/"),
        "glob-dir leaked unprefixed omitted dir:\n{q2}"
    );
}

#[tokio::test]
async fn max_depth_limits_walk_without_false_truncation_and_validates() {
    assert_eq!(MIN_MAX_DEPTH, 1);
    assert_eq!(MAX_MAX_DEPTH, 32);

    let ws = TempWorkspace::new("max-depth");
    ws.write_file("root.rs", "const DEPTH_TOKEN: usize = 0;\n");
    ws.write_file("lvl1/a.rs", "const DEPTH_TOKEN: usize = 1;\n");
    ws.write_file("lvl1/lvl2/b.rs", "const DEPTH_TOKEN: usize = 2;\n");
    ws.write_file("lvl1/lvl2/lvl3/c.rs", "const DEPTH_TOKEN: usize = 3;\n");
    ws.write_file("other/x.rs", "const DEPTH_TOKEN: usize = 4;\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**", "kind": "all", "max_depth": 1 },
                { "type": "glob", "pattern": "**", "kind": "directory", "max_depth": 1 },
                { "type": "glob", "pattern": "**", "kind": "all", "max_depth": 2 },
                { "type": "text", "pattern": "DEPTH_TOKEN", "output_mode": "files_with_matches", "max_depth": 2 },
                { "type": "glob", "pattern": "**/*.rs", "max_depth": null }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let q1_start = out.text.find("## Query 1 ").expect("q1");
    let q2_start = out.text.find("## Query 2 ").expect("q2");
    let q3_start = out.text.find("## Query 3 ").expect("q3");
    let q4_start = out.text.find("## Query 4 ").expect("q4");
    let q5_start = out.text.find("## Query 5 ").expect("q5");
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..q4_start];
    let q4 = &out.text[q4_start..q5_start];
    let q5 = &out.text[q5_start..];

    assert!(
        q1.contains("root.rs") && q1.contains("lvl1/") && q1.contains("other/"),
        "q1:\n{q1}"
    );
    assert!(
        !q1.contains("lvl1/a.rs") && !q1.contains("lvl1/lvl2") && !q1.contains("other/x.rs"),
        "q1 exceeded depth 1:\n{q1}"
    );
    assert!(
        !q1.contains("[truncated"),
        "q1 falsely reported truncation:\n{q1}"
    );

    assert!(q2.contains("lvl1/") && q2.contains("other/"), "q2:\n{q2}");
    assert!(
        !q2.contains("lvl1/lvl2") && !q2.contains("root.rs"),
        "q2:\n{q2}"
    );
    assert!(!q2.contains("[truncated"), "q2:\n{q2}");

    assert!(
        q3.contains("root.rs")
            && q3.contains("lvl1/a.rs")
            && q3.contains("lvl1/lvl2/")
            && q3.contains("other/x.rs"),
        "q3:\n{q3}"
    );
    assert!(
        !q3.contains("lvl1/lvl2/b.rs") && !q3.contains("lvl1/lvl2/lvl3"),
        "q3 exceeded depth 2:\n{q3}"
    );
    assert!(!q3.contains("[truncated"), "q3:\n{q3}");

    assert!(
        q4.contains("root.rs") && q4.contains("lvl1/a.rs") && q4.contains("other/x.rs"),
        "q4:\n{q4}"
    );
    assert!(
        !q4.contains("lvl1/lvl2/b.rs") && !q4.contains("lvl1/lvl2/lvl3/c.rs"),
        "q4 exceeded depth 2:\n{q4}"
    );
    assert!(
        !q4.contains("[truncated") && !q4.contains("[incomplete scan"),
        "q4 falsely reported truncation:\n{q4}"
    );

    assert!(
        q5.contains("lvl1/lvl2/lvl3/c.rs"),
        "null max_depth should behave as unset:\n{q5}"
    );

    let string_depth = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**", "kind": "all", "max_depth": "2" },
                { "type": "glob", "pattern": "**", "kind": "all", "max_depth": 2.0 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(!string_depth.is_error, "{}", string_depth.text);
    for section in string_depth.text.split("## Query ").skip(1) {
        assert!(
            section.contains("root.rs")
                && section.contains("lvl1/a.rs")
                && section.contains("lvl1/lvl2/")
                && section.contains("other/x.rs"),
            "string/int-float max_depth=2 missed expected depth-2 entries:\n{section}"
        );
        assert!(
            !section.contains("lvl1/lvl2/b.rs") && !section.contains("lvl1/lvl2/lvl3"),
            "string/int-float max_depth=2 exceeded depth 2:\n{section}"
        );
    }

    let bad_json = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**", "max_depth": 0 },
                { "type": "glob", "pattern": "**", "max_depth": 33 },
                { "type": "glob", "pattern": "**", "max_depth": -1 },
                { "type": "glob", "pattern": "**", "max_depth": 1.5 },
                { "type": "glob", "pattern": "**", "max_depth": "abc" },
                { "type": "git", "pattern": "status --short", "max_depth": 1 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(
        bad_json.is_error,
        "expected all bad max_depth queries to fail:\n{}",
        bad_json.text
    );
    assert!(
        bad_json
            .text
            .contains("max_depth must be between 1 and 32 (got 0)"),
        "{}",
        bad_json.text
    );
    assert!(
        bad_json
            .text
            .contains("max_depth must be between 1 and 32 (got 33)"),
        "{}",
        bad_json.text
    );
    let bad_sections: Vec<&str> = bad_json.text.split("## Query ").skip(1).collect();
    assert_eq!(bad_sections.len(), 6, "{}", bad_json.text);
    assert!(
        bad_sections[2]
            .contains("Error: 'max_depth' must be a non-negative integer (got number (-1))."),
        "{}",
        bad_sections[2]
    );
    assert!(
        bad_sections[3]
            .contains("Error: 'max_depth' must be a non-negative integer (got number (1.5))."),
        "{}",
        bad_sections[3]
    );
    assert!(
        bad_sections[4]
            .contains("Error: 'max_depth' must be a non-negative integer (got string (len=3))."),
        "{}",
        bad_sections[4]
    );
    assert!(
        bad_json
            .text
            .contains("max_depth is not supported for type: \"git\" queries"),
        "{}",
        bad_json.text
    );

    let mut typed_git = SearchQuery::new(SearchQueryType::Git, "status --short");
    typed_git.max_depth = Some(1);
    let mut typed_zero = SearchQuery::new(SearchQueryType::Text, "DEPTH_TOKEN");
    typed_zero.max_depth = Some(0);
    let mut typed_high = SearchQuery::new(SearchQueryType::Text, "DEPTH_TOKEN");
    typed_high.max_depth = Some(MAX_MAX_DEPTH + 1);
    let typed_errs = run_batch_search_request(
        BatchSearchRequest {
            queries: vec![typed_git, typed_zero, typed_high],
            max_chars: None,
        },
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        typed_errs.is_error,
        "expected typed max_depth errors:\n{}",
        typed_errs.text
    );
    assert!(
        typed_errs
            .text
            .contains("max_depth is not supported for type: \"git\" queries"),
        "{}",
        typed_errs.text
    );
    assert!(
        typed_errs
            .text
            .contains("max_depth must be between 1 and 32 (got 0)"),
        "{}",
        typed_errs.text
    );
    assert!(
        typed_errs
            .text
            .contains("max_depth must be between 1 and 32 (got 33)"),
        "{}",
        typed_errs.text
    );
}

#[tokio::test]
async fn antigravityignore_filters_search_and_glob_with_include_ignored_override() {
    let ws = TempWorkspace::new("agyignore-search");
    ws.write_file(".antigravityignore", "generated/\n*.min.js\n");
    ws.write_file(
        "src/keep.rs",
        "pub const AGY_IGNORE_MARKER: &str = \"keep\";\n",
    );
    ws.write_file(
        "generated/skip.rs",
        "pub const AGY_IGNORE_MARKER: &str = \"skip\";\n",
    );
    ws.write_file("src/bundle.min.js", "const AGY_IGNORE_MARKER = 'min';\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "AGY_IGNORE_MARKER" },
                { "type": "glob", "pattern": "**/*" },
                { "type": "text", "pattern": "AGY_IGNORE_MARKER", "include_ignored": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let q1_start = out.text.find("## Query 1 ").expect("q1");
    let q2_start = out.text.find("## Query 2 ").expect("q2");
    let q3_start = out.text.find("## Query 3 ").expect("q3");
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..];

    assert!(q1.contains("src/keep.rs"), "q1:\n{q1}");
    assert!(
        !q1.contains("generated/skip.rs"),
        "q1 leaked generated:\n{q1}"
    );
    assert!(
        !q1.contains("bundle.min.js"),
        "q1 leaked bundle.min.js:\n{q1}"
    );

    assert!(q2.contains("src/keep.rs"), "q2:\n{q2}");
    assert!(
        !q2.contains("generated/skip.rs"),
        "q2 leaked generated:\n{q2}"
    );
    assert!(
        !q2.contains("bundle.min.js"),
        "q2 leaked bundle.min.js:\n{q2}"
    );

    assert!(
        q3.contains("generated/skip.rs"),
        "include_ignored should penetrate:\n{q3}"
    );
    assert!(
        q3.contains("bundle.min.js"),
        "include_ignored should penetrate:\n{q3}"
    );
}

#[tokio::test]
async fn shared_walk_key_skips_caching_when_exclude_filters_present() {
    use crate::scan::fused::shared_walk_key_for_glob;
    use crate::scan::glob_filter::parse_glob_filter_for_kind;

    let ws = TempWorkspace::new("shared-walk-exclude-filters");
    ws.write_file("excluded_dir/skip_a.rs", "pub fn skip_a() {}\n");
    ws.write_file("excluded_dir/nested/skip_b.rs", "pub fn skip_b() {}\n");
    ws.write_file("z_keep/keep.rs", "pub fn keep() {}\n");

    let q_plain = SearchQuery::new(SearchQueryType::Glob, "**/*");
    let pf_plain = parse_glob_filter_for_kind(Some("**/*"), true, GlobKind::File)
        .unwrap()
        .unwrap();
    assert!(
        shared_walk_key_for_glob(&q_plain, &ws.root, &ws.root, &[Some(&pf_plain), None]).is_some(),
        "unfiltered glob query may use shared walk cache"
    );

    let mut q_excl = SearchQuery::new(SearchQueryType::Glob, "**/*");
    q_excl.glob = Some("!excluded_dir/".to_string());
    let ef_excl = parse_glob_filter_for_kind(Some("!excluded_dir/"), true, GlobKind::File)
        .unwrap()
        .unwrap();
    assert!(
        shared_walk_key_for_glob(
            &q_excl,
            &ws.root,
            &ws.root,
            &[Some(&pf_plain), Some(&ef_excl)],
        )
        .is_none(),
        "glob query with !dir/ exclude_filters must not share unfiltered walk key"
    );

    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**/*" },
                { "type": "glob", "pattern": "**/*", "glob": "!excluded_dir/" },
                { "type": "glob", "pattern": "**,!excluded_dir/" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::new(NoopAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let q1_start = out.text.find("## Query 1 ").expect("q1");
    let q2_start = out.text.find("## Query 2 ").expect("q2");
    let q3_start = out.text.find("## Query 3 ").expect("q3");
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..];
    let q2_body = q2.split_once('\n').map_or("", |(_, body)| body);
    let q3_body = q3.split_once('\n').map_or("", |(_, body)| body);
    assert!(q1.contains("excluded_dir/skip_a.rs"), "q1:\n{q1}");
    assert!(q1.contains("z_keep/keep.rs"), "q1:\n{q1}");
    assert!(
        !q2_body.contains("excluded_dir"),
        "q2 leaked excluded_dir:\n{q2}"
    );
    assert!(q2_body.contains("z_keep/keep.rs"), "q2:\n{q2}");
    assert!(
        !q3_body.contains("excluded_dir"),
        "q3 leaked excluded_dir:\n{q3}"
    );
    assert!(q3_body.contains("z_keep/keep.rs"), "q3:\n{q3}");
}

#[tokio::test]
async fn glob_supports_count_and_summary_output_modes_with_filters_and_budget() {
    let ws = TempWorkspace::new("glob-count-summary");
    ws.write_file("README.md", "# root\n");
    ws.write_file("Makefile", "all:\n");
    ws.write_file("src/main.rs", "fn main() {}\n");
    ws.write_file("src/lib.rs", "pub fn lib() {}\n");
    ws.write_file("src/nested/deep.rs", "pub fn deep() {}\n");
    ws.write_file("src/nested/Asset.TS", "export const a = 1;\n");
    ws.write_file("docs/guide.md", "# guide\n");

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**/*", "output_mode": "count" },
                { "type": "glob", "pattern": "**/*", "output_mode": "summary" },
                { "type": "glob", "pattern": "**/*", "output_mode": "summary", "file_type": "rs", "max_depth": 2 },
                { "type": "glob", "pattern": "**/*", "kind": "directory", "output_mode": "count" },
                { "type": "glob", "pattern": "**/*", "kind": "all", "output_mode": "summary" },
                { "type": "glob", "pattern": "*.rs", "path": "src/main.rs", "output_mode": "summary" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    assert!(!out.is_error, "unexpected error: {}", out.text);

    let q1_start = out.text.find("## Query 1 ").expect("q1");
    let q2_start = out.text.find("## Query 2 ").expect("q2");
    let q3_start = out.text.find("## Query 3 ").expect("q3");
    let q4_start = out.text.find("## Query 4 ").expect("q4");
    let q5_start = out.text.find("## Query 5 ").expect("q5");
    let q6_start = out.text.find("## Query 6 ").expect("q6");
    let q1 = &out.text[q1_start..q2_start];
    let q2 = &out.text[q2_start..q3_start];
    let q3 = &out.text[q3_start..q4_start];
    let q4 = &out.text[q4_start..q5_start];
    let q5 = &out.text[q5_start..q6_start];
    let q6 = &out.text[q6_start..];

    assert!(
        q1.contains("Total: 7 files across 4 directories")
            && q1.contains("./: 2")
            && q1.contains("src/: 2")
            && q1.contains("src/nested/: 2")
            && q1.contains("docs/: 1"),
        "glob count:\n{q1}"
    );
    assert!(
        q2.contains("Total: 7 files across 4 directories")
            && q2.contains("Top dirs:")
            && q2.contains("Extensions:")
            && q2.contains(".rs (3)")
            && q2.contains(".md (2)")
            && q2.contains(".ts (1)")
            && q2.contains("(no ext) (1)"),
        "glob summary:\n{q2}"
    );
    assert!(
        q3.contains("Total: 2 files across 1 directory")
            && q3.contains("Top dirs: src/ (2)")
            && q3.contains("Extensions: .rs (2)"),
        "filtered glob summary:\n{q3}"
    );
    assert!(
        q4.contains("Total: 3 directories") && q4.contains("./: 2") && q4.contains("src/: 1"),
        "glob kind=directory count:\n{q4}"
    );
    assert!(
        q5.contains("Total: 10 entries (7 files, 3 directories)")
            && q5.contains("Extensions:")
            && q5.contains(".rs (3)"),
        "glob kind=all summary:\n{q5}"
    );
    assert!(
        q6.contains("Total: 1 file across 1 directory")
            && q6.contains("Top dirs: src/ (1)")
            && q6.contains("Extensions: .rs (1)"),
        "single-file glob summary:\n{q6}"
    );

    // Budget enforcement on count/summary output.
    let tight = run_batch_search(
        json!({
            "max_chars": 200,
            "queries": [
                { "type": "glob", "pattern": "**/*", "output_mode": " Count " }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::with_inline_max_bytes(220),
        analyzer,
    )
    .await;
    assert!(!tight.is_error, "{}", tight.text);
    assert!(tight.text.chars().count() <= 200, "{}", tight.text);
    assert!(tight.text.len() <= 220, "{}", tight.text);
}

#[tokio::test]
async fn git_and_glob_reject_inapplicable_content_search_parameters() {
    let ws = TempWorkspace::new("inapplicable-params");
    ws.write_file("a.rs", "fn a() {}\n");

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "git", "pattern": "status", "glob": "*.rs" },
                { "type": "git", "pattern": "status", "case_sensitive": false },
                { "type": "git", "pattern": "status", "sort_by": "mtime", "context_lines": 2 },
                { "type": "git", "pattern": "status", "enclosing": true, "exclude_comments": true },
                { "type": "glob", "pattern": "**/*.rs", "enclosing": true },
                { "type": "glob", "pattern": "**/*.rs", "exclude_comments": true, "context_lines": 1 },
                { "type": "glob", "pattern": "**/*.rs", "multiline": true, "word_boundary": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        out.is_error,
        "all invalid queries should fail:\n{}",
        out.text
    );
    assert!(
        out.text
            .contains("Parameter(s) not supported for type: \"git\" queries: glob"),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("Parameter(s) not supported for type: \"git\" queries: case_sensitive"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains(
            "Parameter(s) not supported for type: \"git\" queries: sort_by, context_lines"
        ),
        "{}",
        out.text
    );
    assert!(
        out.text.contains(
            "Parameter(s) not supported for type: \"git\" queries: enclosing, exclude_comments"
        ),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("Parameter(s) not supported for type: \"glob\" queries: enclosing"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains(
            "Parameter(s) not supported for type: \"glob\" queries: exclude_comments, context_lines"
        ),
        "{}",
        out.text
    );
    assert!(
        out.text.contains(
            "Parameter(s) not supported for type: \"glob\" queries: multiline, word_boundary"
        ),
        "{}",
        out.text
    );
}
