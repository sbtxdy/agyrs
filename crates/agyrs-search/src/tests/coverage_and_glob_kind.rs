//! Coverage-gap banners, oversized skip tracking, `[Base: ...]` compression,
//! `glob` directory discovery (`kind`), and `agyrs-edits` transient file filtering tests.

use super::TempWorkspace;
use crate::{
    BatchSearchRequest, GlobKind, SearchQuery, SearchQueryType, run_batch_search,
    run_batch_search_request,
};
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer, ToolRuntimeConfig};
use serde_json::json;
use std::sync::Arc;

#[test]
fn read_after_stat_limits_growth_and_propagates_errors() {
    use crate::decode::read_after_stat;
    use std::io::{Cursor, ErrorKind, Read};

    for len in [7, 8, 9, 100] {
        let data = vec![b'x'; len];
        let mut reader = Cursor::new(&data);
        let result = read_after_stat(&mut reader, 3, 8).unwrap();
        assert_eq!(reader.position(), len.min(9) as u64);
        assert_eq!(result, (len <= 8).then_some(data));
    }

    struct Failed;
    impl Read for Failed {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(ErrorKind::PermissionDenied.into())
        }
    }
    let mut prefix = Cursor::new(b"short");
    let err = read_after_stat((&mut prefix).chain(Failed), 3, 8).unwrap_err();
    assert_eq!(prefix.position(), 5);
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
}

#[test]
fn explicit_binary_probe_is_part_of_the_read_budget() {
    use crate::decode::{probe_text_reader, read_after_stat};
    use agyrs_core::encoding::RequestedEncoding;
    use std::io::Cursor;

    // A file can grow after the handle was measured. Count the original
    // reader, including the 8 KiB binary sample, and check its bytes exactly.
    const LIMIT: usize = 10_000;
    for len in [3, 8192, LIMIT, LIMIT + 1, LIMIT * 2] {
        let data: Vec<_> = (0..len).map(|i| b'a' + (i % 23) as u8).collect();
        let mut source = Cursor::new(&data);
        let reader = probe_text_reader(&mut source, len.min(9000), RequestedEncoding::Auto)
            .unwrap()
            .unwrap();
        let result = read_after_stat(reader, len.min(9000), LIMIT).unwrap();
        assert_eq!(source.position() as usize, len.min(LIMIT + 1));
        assert_eq!(result, (len <= LIMIT).then_some(data));
    }
    for observed in [0, LIMIT] {
        let mut binary = Cursor::new(vec![0; LIMIT]);
        assert!(
            probe_text_reader(&mut binary, observed, RequestedEncoding::Auto)
                .unwrap()
                .is_none()
        );
        assert_eq!(binary.position(), 8192);
    }
}

#[test]
fn explicit_probe_handles_short_and_interrupted_reads() {
    use crate::decode::probe_text_reader;
    use agyrs_core::encoding::RequestedEncoding;
    use std::io::{ErrorKind, Read};

    struct InterruptedOnce(bool);
    impl Read for InterruptedOnce {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            if std::mem::take(&mut self.0) {
                return Err(ErrorKind::Interrupted.into());
            }
            Ok(0)
        }
    }
    let short = InterruptedOnce(true).chain(&b"x"[..]).chain(&b"\0\0\0"[..]);
    assert!(
        probe_text_reader(short, 4, RequestedEncoding::Utf8)
            .unwrap()
            .is_none()
    );
}

#[test]
fn explicit_file_reports_binary_and_late_oversize_separately() {
    use crate::ast::AstCaches;
    use crate::parse::types::{QueryBudget, SINGLE_FILE_SEARCH_MAX_BYTES};
    use crate::scan::engine::{TextSearchParams, run_text_or_regex_search};

    let ws = TempWorkspace::new("oversized-direct");
    let path = ws.write_file("growing.txt", "needle\n");
    let before = path.metadata().unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(SINGLE_FILE_SEARCH_MAX_BYTES as u64 + 1)
        .unwrap();
    let scan = |target_meta: &std::fs::Metadata| {
        let (result, _) = run_text_or_regex_search(&TextSearchParams {
            query: &SearchQuery::new(SearchQueryType::Text, "needle"),
            search_root: &path,
            base_cwd: &ws.root,
            target_meta,
            budget: &QueryBudget::from_timeout_secs(10),
            ast_analyzer: &NoopAstAnalyzer,
            ast_caches: &AstCaches::new(),
        })
        .unwrap();
        assert!(result.files.is_empty());
        result.single_file_skip_note
    };
    assert_eq!(
        scan(&before).as_deref(),
        Some("[skipped: file exceeds 50 MiB limit]")
    );
    std::fs::write(&path, [0; 1024]).unwrap();
    assert_eq!(
        scan(&path.metadata().unwrap()).as_deref(),
        Some("[skipped: binary file]")
    );
}

#[tokio::test]
async fn oversized_file_reports_incomplete_scan_banner_and_skip_note() {
    let ws = TempWorkspace::new("oversized-skip");
    let big_content = format!(
        "OVERSIZED_NEEDLE\n{}",
        "a".repeat(crate::parse::types::DIR_SEARCH_MAX_FILE_BYTES + 1)
    );
    ws.write_file("big/huge.txt", &big_content);

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "OVERSIZED_NEEDLE" },
                { "type": "text", "pattern": "OVERSIZED_NEEDLE", "path": "big/huge.txt" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let mut sections = out.text.split("## Query 2 ");
    let q1 = sections.next().expect("q1 section");
    let q2 = sections.next().expect("q2 section");

    assert!(
        q1.contains("[incomplete scan: 1 oversized; matches are a lower bound]"),
        "missing incomplete banner in q1:\n{q1}"
    );
    assert!(
        q1.contains("skipped 1 oversized file (>8 MiB): big/huge.txt"),
        "missing oversized skip note in q1:\n{q1}"
    );
    assert!(
        q1.contains("50 MiB cap"),
        "missing 50 MiB hint in q1:\n{q1}"
    );
    assert!(
        q1.contains("(no matches)"),
        "missing no matches in q1:\n{q1}"
    );

    assert!(
        q2.contains("  1: OVERSIZED_NEEDLE"),
        "direct path search should match oversized file:\n{q2}"
    );
    assert!(
        !q2.contains("[incomplete scan:"),
        "direct path search should not report incomplete scan:\n{q2}"
    );
}

#[tokio::test]
async fn summary_mode_marks_incomplete_scan_only_when_coverage_gap_exists() {
    let ws_gap = TempWorkspace::new("summary-gap");
    ws_gap.write_file("src/ok.txt", "SUMMARY_NEEDLE\n");
    ws_gap.write_file(
        "src/huge.txt",
        &format!(
            "SUMMARY_NEEDLE\n{}",
            "x".repeat(crate::parse::types::DIR_SEARCH_MAX_FILE_BYTES + 1)
        ),
    );

    let analyzer = Arc::new(NoopAstAnalyzer);
    let gap_out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "SUMMARY_NEEDLE", "output_mode": "summary" },
                { "type": "text", "pattern": "ABSENT_TOKEN_XYZ", "output_mode": "summary" }
            ]
        }),
        &ws_gap.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!gap_out.is_error, "unexpected error: {}", gap_out.text);
    let mut parts = gap_out.text.split("## Query 2 ");
    let q1 = parts.next().expect("q1");
    let q2 = parts.next().expect("q2");

    assert!(
        q1.contains("Total: 1 matches across 1 files (incomplete scan; lower bound)"),
        "expected incomplete marker on Total line:\n{q1}"
    );
    assert!(
        q1.contains("skipped 1 oversized file (>8 MiB): src/huge.txt"),
        "expected oversized skip note in summary:\n{q1}"
    );
    assert!(
        q2.contains("[incomplete scan: 1 oversized; matches are a lower bound]\n(no matches)"),
        "expected incomplete banner above empty summary:\n{q2}"
    );

    let ws_clean = TempWorkspace::new("summary-clean");
    ws_clean.write_file("src/ok.txt", "SUMMARY_NEEDLE\n");
    let clean_out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "SUMMARY_NEEDLE", "output_mode": "summary" }
            ]
        }),
        &ws_clean.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!clean_out.is_error, "unexpected error: {}", clean_out.text);
    assert!(
        clean_out.text.contains("Total: 1 matches across 1 files"),
        "{}",
        clean_out.text
    );
    assert!(
        !clean_out.text.contains("(incomplete scan; lower bound)"),
        "clean summary should not report incomplete scan:\n{}",
        clean_out.text
    );
    assert!(
        !clean_out.text.contains("[incomplete scan:"),
        "clean summary should not emit banner:\n{}",
        clean_out.text
    );
}

#[tokio::test]
async fn max_results_truncation_does_not_report_incomplete_scan() {
    let ws = TempWorkspace::new("max-results-no-incomplete");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
        ws.write_file(
            &format!("src/{name}"),
            "CAP_TOKEN 1\nCAP_TOKEN 2\nCAP_TOKEN 3\n",
        );
    }

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "CAP_TOKEN", "max_results": 2 },
                { "type": "text", "pattern": "CAP_TOKEN", "output_mode": "files_with_matches", "max_results": 2 },
                { "type": "text", "pattern": "CAP_TOKEN", "output_mode": "count", "max_results": 2 },
                { "type": "text", "pattern": "CAP_TOKEN", "output_mode": "summary", "max_results": 2 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text.contains(
            "[truncated at 2 matches; 5 files total (4 omitted); omitted dirs: src/ (4)]"
        ),
        "expected normal content truncation with total files and omitted dirs:\n{}",
        out.text
    );
    assert!(
        out.text.contains("[truncated; showing 2 of 5 files"),
        "expected normal file-list truncation:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("[incomplete scan:"),
        "max_results truncation must not emit incomplete scan banner:\n{}",
        out.text
    );
    assert!(
        !out.text.contains("(incomplete scan; lower bound)"),
        "max_results truncation must not mark summary as incomplete:\n{}",
        out.text
    );
}

#[tokio::test]
async fn glob_kind_directory_all_and_validation() {
    assert_eq!(GlobKind::File.as_str(), "file");
    assert_eq!(GlobKind::Directory.as_str(), "directory");
    assert_eq!(GlobKind::All.as_str(), "all");

    let ws = TempWorkspace::new("glob-kind");
    ws.write_file("packages/alpha/index.ts", "export const a = 1;\n");
    ws.write_file("packages/beta/sub/deep.ts", "export const b = 2;\n");
    std::fs::create_dir_all(ws.root.join("packages/empty_dir")).expect("create empty dir");
    ws.write_file("node_modules/ignored_pkg/index.js", "module.exports = 1;\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**/*", "kind": "directory" },
                { "type": "glob", "pattern": "packages/*/", "kind": "directory", "with_stats": true },
                { "type": "glob", "pattern": "**/*", "kind": "all", "with_stats": true },
                { "type": "glob", "pattern": "*", "path": "packages/alpha/index.ts", "kind": "directory" },
                { "type": "text", "pattern": "export", "kind": "directory" },
                { "type": "glob", "pattern": "*", "kind": "bogus" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out.is_error, "expected partial success:\n{}", out.text);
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

    assert!(q1.contains("packages/\n"), "q1:\n{q1}");
    assert!(q1.contains("packages/alpha/\n"), "q1:\n{q1}");
    assert!(q1.contains("packages/empty_dir/"), "q1:\n{q1}");
    assert!(q1.contains("packages/beta/sub/"), "q1:\n{q1}");
    assert!(!q1.contains("index.ts"), "q1 must exclude files:\n{q1}");
    assert!(
        !q1.contains("node_modules"),
        "q1 must skip ignored dirs:\n{q1}"
    );

    assert!(q2.contains("packages/alpha/ (dir)"), "q2:\n{q2}");
    assert!(q2.contains("packages/beta/ (dir)"), "q2:\n{q2}");
    assert!(q2.contains("packages/empty_dir/ (dir)"), "q2:\n{q2}");
    assert!(
        !q2.contains("packages/beta/sub/"),
        "packages/*/ should match direct children only:\n{q2}"
    );

    assert!(q3.contains("packages/empty_dir/ (dir)"), "q3:\n{q3}");
    assert!(
        q3.contains("packages/alpha/index.ts (1 line, "),
        "q3:\n{q3}"
    );
    assert!(!q3.contains("node_modules"), "q3:\n{q3}");

    assert!(q4.contains("(no directories matched)"), "q4:\n{q4}");
    assert!(
        q5.contains("kind is only supported for type: \"glob\" queries"),
        "q5:\n{q5}"
    );
    assert!(q6.contains("queries[5].kind"), "q6:\n{q6}");
    assert!(
        q6.contains("Invalid kind (supported: file, directory, all). Got string."),
        "q6:\n{q6}"
    );
    assert!(!q6.contains("bogus"), "q6:\n{q6}");

    let mut bad_typed = SearchQuery::new(SearchQueryType::Text, "export");
    bad_typed.kind = GlobKind::All;
    let typed_out = run_batch_search_request(
        BatchSearchRequest {
            queries: vec![bad_typed],
            max_chars: None,
        },
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(
        typed_out.is_error,
        "expected typed kind rejection:\n{}",
        typed_out.text
    );
    assert!(
        typed_out
            .text
            .contains("kind is only supported for type: \"glob\" queries"),
        "{}",
        typed_out.text
    );
}

#[tokio::test]
async fn walk_always_ignores_agyrs_edits_transient_files_even_with_include_ignored() {
    let ws = TempWorkspace::new("transient-files");
    ws.write_file("src/real.rs", "TRANSIENT_PROBE\n");
    ws.write_file("src/.hidden_real.rs", "TRANSIENT_PROBE\n");
    ws.write_file("src/.foo.rs.agy-tmp-123-1", "TRANSIENT_PROBE\n");
    ws.write_file("src/.foo.rs.agy-bak-123-2", "TRANSIENT_PROBE\n");
    ws.write_file("src/.foo.rs.agy-rb-123-3", "TRANSIENT_PROBE\n");
    ws.write_file("src/.foo.rs.agy-link-123-4", "TRANSIENT_PROBE\n");
    ws.write_file("src/.agy-lock-42", "TRANSIENT_PROBE\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "TRANSIENT_PROBE", "include_ignored": true },
                { "type": "glob", "pattern": "**/*", "include_ignored": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let mut parts = out.text.split("## Query 2 ");
    let q1 = parts.next().expect("q1");
    let q2 = parts.next().expect("q2");

    for (label, section) in [("text", q1), ("glob", q2)] {
        assert!(section.contains("src/real.rs"), "{label}:\n{section}");
        assert!(
            section.contains("src/.hidden_real.rs"),
            "{label} should still include normal hidden files:\n{section}"
        );
        assert!(
            !section.contains(".agy-tmp-"),
            "{label} leaked tmp file:\n{section}"
        );
        assert!(
            !section.contains(".agy-bak-"),
            "{label} leaked bak file:\n{section}"
        );
        assert!(
            !section.contains(".agy-rb-"),
            "{label} leaked rb file:\n{section}"
        );
        assert!(
            !section.contains(".agy-link-"),
            "{label} leaked link temp file:\n{section}"
        );
        assert!(
            !section.contains(".agy-lock-"),
            "{label} leaked lock file:\n{section}"
        );
    }
}

#[tokio::test]
async fn common_base_dir_header_compresses_multi_file_output_and_budgeted_pack() {
    let ws = TempWorkspace::new("common-base");
    let prefix = "packages/workspace/services/billing";
    let names = ["invoice.rs", "ledger.rs", "payment.rs", "refund.rs"];
    for name in names {
        ws.write_file(
            &format!("{prefix}/{name}"),
            &format!(
                "fn handle_{}() {{ BASE_TOKEN }}\nlet done = true;\n",
                name.trim_end_matches(".rs")
            ),
        );
    }

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "BASE_TOKEN", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "BASE_TOKEN", "output_mode": "count" },
                { "type": "text", "pattern": "BASE_TOKEN", "output_mode": "content" },
                { "type": "glob", "pattern": "**/*.rs" }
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
    let q1 = out.text[q1_start..q2_start].trim_end();
    let q2 = out.text[q2_start..q3_start].trim_end();
    let q3 = out.text[q3_start..q4_start].trim_end();
    let q4 = out.text[q4_start..].trim_end();

    let expected_base_line = format!("[Base: \"{prefix}\"]");
    let uncompressed_q1 = format!(
        "## Query 1 [text] BASE_TOKEN\n{}",
        names
            .iter()
            .map(|n| format!("{prefix}/{n}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(q1.contains(&expected_base_line), "q1:\n{q1}");
    assert!(
        q1.len() < uncompressed_q1.len(),
        "expected [Base: ...] to strictly reduce byte size: compressed={}B vs uncompressed={}B\n{q1}",
        q1.len(),
        uncompressed_q1.len()
    );
    assert!(!q1.contains(&format!("{prefix}/invoice.rs")), "q1:\n{q1}");

    for (label, section) in [("count", q2), ("content", q3), ("glob", q4)] {
        assert!(section.contains(&expected_base_line), "{label}:\n{section}");
        assert!(section.contains("invoice.rs"), "{label}:\n{section}");
        assert!(
            !section.contains(&format!("{prefix}/invoice.rs")),
            "{label} should use stripped relative paths:\n{section}"
        );
    }

    let ws_budget = TempWorkspace::new("common-base-budget");
    let mut many_lines = String::new();
    for i in 0..25 {
        many_lines.push_str(&format!(
            "let row_{i:02} = PACK_TOKEN; // extra padding text to force budget packing\n"
        ));
    }
    for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
        ws_budget.write_file(&format!("{prefix}/{name}"), &many_lines);
    }
    ws_budget.write_file(
        &format!("{prefix}/oversized.txt"),
        &"z".repeat(crate::parse::types::DIR_SEARCH_MAX_FILE_BYTES + 1),
    );

    let budget_cfg = ToolRuntimeConfig {
        inline_max_bytes: 1_400,
        call_timeout_secs: 30,
        ..ToolRuntimeConfig::default()
    };
    let budget_out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "PACK_TOKEN", "max_results": 100 }
            ]
        }),
        &ws_budget.root,
        budget_cfg,
        analyzer,
    )
    .await;

    assert!(
        !budget_out.is_error,
        "unexpected error: {}",
        budget_out.text
    );
    assert!(
        budget_out.text.len() <= budget_cfg.inline_max_bytes,
        "budget output {}B exceeded {}B",
        budget_out.text.len(),
        budget_cfg.inline_max_bytes
    );
    assert_eq!(
        budget_out
            .text
            .matches("[incomplete scan: 1 oversized; matches are a lower bound]")
            .count(),
        1,
        "incomplete banner must appear exactly once under budget packing:\n{}",
        budget_out.text
    );
    assert_eq!(
        budget_out.text.matches(&expected_base_line).count(),
        1,
        "[Base: ...] header must appear once under budget packing:\n{}",
        budget_out.text
    );
    assert!(
        budget_out.text.contains("\na.rs\n") && budget_out.text.contains("\nd.rs\n"),
        "expected files covered with short relative paths under budget packing:\n{}",
        budget_out.text
    );
    assert!(
        !budget_out.text.contains(&format!("{prefix}/a.rs")),
        "budgeted output should use short relative path:\n{}",
        budget_out.text
    );
}

#[tokio::test]
async fn empty_search_results_emit_actionable_hints() {
    let ws = TempWorkspace::new("empty-hints");
    ws.write_file("src/app.rs", "pub fn AlphaFeature() {}\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "alphafeature", "case_sensitive": true },
                { "type": "text", "pattern": "missing_token", "case_sensitive": false, "path": "src", "file_type": "rs" },
                { "type": "glob", "pattern": "**/dist/*.js" },
                { "type": "glob", "pattern": "**/*feature*/**/*.rs" },
                { "type": "glob", "pattern": "**/*app*" }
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
    let q4_start = out.text.find("## Query 4 ").expect("q4");
    let q5_start = out.text.find("## Query 5 ").expect("q5");
    let q3 = &out.text[q3_start..q4_start];
    let q4 = &out.text[q4_start..q5_start];
    let q5 = &out.text[q5_start..];

    assert!(
        q4.contains("(no files matched)") && q4.contains("shorter globs"),
        "{q4}"
    );
    assert!(
        q5.contains("app.rs") && !q5.contains("shorter globs"),
        "{q5}"
    );
    assert!(
        q1.contains("(no matches)")
            && q1.contains("Hint:")
            && q1.contains("try case_sensitive: false")
            && q1.contains("include_ignored: true"),
        "q1 missing actionable hint:\n{q1}"
    );
    assert!(
        q2.contains("(no matches)")
            && q2.contains("Hint:")
            && q2.contains("widen 'glob'/'file_type'")
            && q2.contains("broaden 'path'"),
        "q2 missing actionable hint:\n{q2}"
    );
    assert!(
        q3.contains("Hint: set include_ignored: true to include gitignored/build paths."),
        "q3 missing glob include_ignored hint:\n{q3}"
    );
}

#[tokio::test]
async fn batch_search_cancellation_stops_text_glob_and_sink_cleanly() {
    let ws = TempWorkspace::new("search-cancel");
    let big_file: String = (1..=600)
        .map(|i| format!("row_{i:04} CANCEL_NEEDLE payload\n"))
        .collect();
    ws.write_file("src/a.txt", &big_file);
    ws.write_file("src/b.txt", &big_file);

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();

    let out = crate::run_batch_search_with_cancel(
        json!({
            "queries": [
                { "type": "text", "pattern": "CANCEL_NEEDLE" },
                { "type": "glob", "pattern": "**/*.txt" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
        Some(cancelled.clone()),
    )
    .await;
    assert!(
        out.is_error,
        "cancelled search must report error: {}",
        out.text
    );
    assert!(
        out.text.contains("Search cancelled."),
        "expected cancellation text, got:\n{}",
        out.text
    );

    // Verify ripgrep sink stops mid-file once the 256-hit checkpoint sees cancellation.
    let q = SearchQuery::new(SearchQueryType::Text, "CANCEL_NEEDLE");
    let compiled = crate::scan::matcher::compile_matcher(&q).expect("compile");
    let crate::scan::matcher::CompiledMatcher::SingleLine { matcher, .. } = compiled else {
        panic!("expected single line matcher");
    };
    let mut searcher =
        crate::scan::matcher::build_searcher(0, crate::parse::types::OutputMode::Count);
    let mut sink = crate::scan::matcher::LineCollectSink {
        matcher: &matcher,
        word_scan_regex: None,
        output_mode: crate::parse::types::OutputMode::Count,
        collect_lines: false,
        per_file_cap: usize::MAX,
        cancel: Some(&cancelled),
        lines: Vec::new(),
        match_count: 0,
        file_truncated: false,
        cancelled: false,
        checked_hits: 0,
        checked_bytes: 0,
    };
    grep_searcher::Searcher::search_slice(&mut searcher, &matcher, big_file.as_bytes(), &mut sink)
        .expect("search_slice");
    assert!(sink.cancelled, "sink must stop on cancelled token");
    assert!(
        sink.match_count < 300,
        "sink should stop at the 256-hit checkpoint instead of scanning all 600 hits (got {})",
        sink.match_count
    );
}

#[test]
fn coverage_disclosure_separates_unreachable_dirs_from_reached_file_skips() {
    use crate::parse::types::SkipNotesInfo;
    use crate::render::summary::{format_incomplete_scan_banner, format_skip_notes};

    // Binary skips alone on a clean repo must NOT emit an incomplete banner or skip noise.
    let clean_with_bin = SkipNotesInfo {
        binary_skipped: 3,
        ..SkipNotesInfo::default()
    };
    assert!(clean_with_bin.is_empty());
    assert!(format_incomplete_scan_banner(false, false, &clean_with_bin).is_none());
    assert!(format_skip_notes(&clean_with_bin, true).is_empty());

    // Unreachable directories (blind spots) must be distinguished clearly from file-level skips.
    let mixed = SkipNotesInfo {
        unreachable_dirs: 2,
        unreachable_dir_samples: vec![
            "secret/ (EACCES)".to_string(),
            "locked/ (EACCES)".to_string(),
        ],
        skipped_errors: 1,
        skipped_samples: vec!["broken.txt (EACCES)".to_string()],
        oversized_skipped: 1,
        oversized_samples: vec!["dump.log".to_string()],
        binary_skipped: 4,
        ..SkipNotesInfo::default()
    };
    let banner = format_incomplete_scan_banner(false, false, &mixed).expect("incomplete banner");
    assert!(
        banner.contains("2 unreachable dirs (blind spot)"),
        "banner missing blind-spot dir disclosure: {banner}"
    );
    assert!(
        banner.contains("1 oversized") && banner.contains("1 unreadable"),
        "banner missing reached-file skips: {banner}"
    );
    let notes = format_skip_notes(&mixed, true);
    assert!(
        notes.contains("[note: 2 unreachable directories (not entered — coverage blind spot): secret/ (EACCES), locked/ (EACCES)]"),
        "notes missing unreachable dir detail:\n{notes}"
    );
    assert!(
        notes.contains("[note: skipped 1 unreadable path: broken.txt (EACCES)]"),
        "notes missing unreadable file detail:\n{notes}"
    );
    assert!(
        notes.contains("[note: skipped 4 reached binary files]"),
        "notes missing exact reached binary count:\n{notes}"
    );
}

#[test]
fn glob_incomplete_scan_banner_survives_budget_truncation() {
    use crate::parse::types::{ExecutedQuerySection, OutputMode, QueryBudget};
    use crate::render::batch_budget::format_batch_search_output;
    use crate::scan::glob::{GlobFinalizeParams, finalize_glob_walk_output};
    use crate::scan::glob_filter::parse_glob_filter_for_kind;
    use crate::scan::walk::WalkResult;

    let ws = TempWorkspace::new("glob-banner-budget");
    let files: Vec<String> = (0..120)
        .map(|i| format!("packages/services/module_{i:03}/handler_component_{i:03}.rs"))
        .collect();
    let walked = WalkResult {
        files,
        truncated: false,
        timed_out: false,
        cancelled: false,
        dirs_truncated: false,
        unreachable_dirs: 2,
        unreachable_dir_samples: vec![
            "restricted_a/ (EACCES)".to_string(),
            "restricted_b/ (EACCES)".to_string(),
        ],
        skipped_errors: 1,
        skipped_samples: vec!["broken.gitignore (EACCES)".to_string()],
    };
    let expected_banner = "[incomplete scan: 2 unreachable dirs (blind spot), 1 unreadable; matches are a lower bound]";
    let budget = QueryBudget::from_timeout_secs(10);
    let pf = parse_glob_filter_for_kind(Some("**/*"), false, GlobKind::File)
        .expect("parse glob")
        .expect("some filter");

    // 1. All glob output branches (lists, count, summary, totals, and empty)
    //    place `[incomplete scan: ...]` at the top and never duplicate `[note: ...]` at the tail.
    for (mode, max_results) in [
        (OutputMode::Content, 200usize),
        (OutputMode::Content, 10usize),
        (OutputMode::Count, 200usize),
        (OutputMode::Summary, 200usize),
        (OutputMode::Totals, 200usize),
    ] {
        let mut q = SearchQuery::new(SearchQueryType::Glob, "**/*");
        q.output_mode = mode;
        q.max_results = max_results;
        let body = finalize_glob_walk_output(
            &walked,
            &GlobFinalizeParams {
                query: &q,
                pattern: "**/*",
                pattern_filter: &pf,
                extra_glob_filter: None,
                search_root: &ws.root,
                base_cwd: &ws.root,
                rel_prefix: None,
                budget: &budget,
                pre_mtimes: None,
            },
        )
        .text;
        assert!(
            body.starts_with(expected_banner),
            "mode={mode:?} max_results={max_results} must start with incomplete banner:\n{body}"
        );
        assert!(
            !body.contains("[note:"),
            "mode={mode:?} max_results={max_results} must not duplicate skip notes at tail:\n{body}"
        );
    }

    let empty_budget_walk = WalkResult {
        dirs_truncated: true,
        truncated: true,
        ..WalkResult::default()
    };
    let q_empty = SearchQuery::new(SearchQueryType::Glob, "**/*");
    let empty_body = finalize_glob_walk_output(
        &empty_budget_walk,
        &GlobFinalizeParams {
            query: &q_empty,
            pattern: "**/*",
            pattern_filter: &pf,
            extra_glob_filter: None,
            search_root: &ws.root,
            base_cwd: &ws.root,
            rel_prefix: None,
            budget: &budget,
            pre_mtimes: None,
        },
    )
    .text;
    assert!(
        empty_body
            .starts_with("[incomplete scan: scan budget reached; matches are a lower bound]\n"),
        "empty budget-exceeded glob must start with incomplete banner:\n{empty_body}"
    );

    // 2. Single-query tight budget head-truncation preserves the top incomplete banner.
    let mut q_list = SearchQuery::new(SearchQueryType::Glob, "**/*");
    q_list.max_results = 200;
    let glob_body = finalize_glob_walk_output(
        &walked,
        &GlobFinalizeParams {
            query: &q_list,
            pattern: "**/*",
            pattern_filter: &pf,
            extra_glob_filter: None,
            search_root: &ws.root,
            base_cwd: &ws.root,
            rel_prefix: None,
            budget: &budget,
            pre_mtimes: None,
        },
    );
    let glob_section = glob_body.into_section("## Query 1 [glob] **/*".to_string());
    let (single_out, single_failed) =
        format_batch_search_output(std::slice::from_ref(&glob_section), 240, 240);
    assert!(!single_failed);
    assert!(
        single_out.chars().count() <= 240 && single_out.len() <= 240,
        "exceeded single budget: {}c/{}B\n{single_out}",
        single_out.chars().count(),
        single_out.len()
    );
    assert!(
        single_out.contains(expected_banner),
        "single-query tight budget truncated incomplete banner:\n{single_out}"
    );

    // 3. Multi-query tight budget protects the banner via `compute_section_floors` even when
    //    multiple sibling queries compete for space.
    let sibling_body = "very/long/sibling/output/file_entry_padding_0123456789.txt\n".repeat(120);
    let siblings = [
        glob_section,
        ExecutedQuerySection::ok("## Query 2 [glob] **/*.txt".to_string(), &sibling_body),
        ExecutedQuerySection::ok("## Query 3 [glob] **/*.log".to_string(), &sibling_body),
        ExecutedQuerySection::ok("## Query 4 [glob] **/*.tmp".to_string(), &sibling_body),
    ];
    let (multi_out, multi_failed) = format_batch_search_output(&siblings, 360, 360);
    assert!(!multi_failed);
    assert!(
        multi_out.chars().count() <= 360 && multi_out.len() <= 360,
        "exceeded multi budget: {}c/{}B\n{multi_out}",
        multi_out.chars().count(),
        multi_out.len()
    );
    assert!(
        multi_out.contains(expected_banner),
        "multi-query tight budget truncated glob incomplete banner:\n{multi_out}"
    );
}

#[tokio::test]
async fn empty_search_prioritizes_explicit_filters_and_bare_directory_glob_hint() {
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    let ws = TempWorkspace::new("empty-hint-priority");
    ws.write_file("src/app.rs", "pub fn Alpha() {}\n");
    ws.write_file("crates/foo/lib.rs", "pub fn beta() {}\n");

    static HINT_ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = HINT_ENGINE.get_or_init(WorkspaceEngine::new_default);
    let hot_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    let payload = json!({
        "queries": [
            {
                "type": "text",
                "pattern": "missing",
                "word_boundary": true,
                "exclude_comments": true,
                "enclosing_role": "def"
            },
            {
                "type": "text",
                "pattern": "missing",
                "path": "src",
                "max_depth": 1
            },
            { "type": "text", "pattern": "Alpha", "glob": "src" },
            { "type": "text", "pattern": "beta", "glob": "crates/foo" },
            { "type": "glob", "pattern": "crates/foo" },
            { "type": "text", "pattern": "beta", "path": "crates", "glob": "foo" }
        ]
    });

    let cold = run_batch_search(
        payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let hot = run_batch_search(payload, &ws.root, hot_cfg, analyzer).await;
    assert!(!cold.is_error, "cold error:\n{}", cold.text);
    assert!(!hot.is_error, "hot error:\n{}", hot.text);
    assert_eq!(
        hot.text, cold.text,
        "warm/cold empty recovery hints must match exactly"
    );

    let starts: Vec<usize> = (1..=6)
        .map(|i| {
            hot.text
                .find(&format!("## Query {i} "))
                .unwrap_or_else(|| panic!("missing ## Query {i} in:\n{}", hot.text))
        })
        .collect();
    let sec = |idx: usize| -> &str {
        let end = starts.get(idx + 1).copied().unwrap_or(hot.text.len());
        &hot.text[starts[idx]..end]
    };

    // 1) Three explicit filters fill all 3 hint slots; defaults do not crowd them out.
    let q1 = sec(0);
    assert!(
        q1.contains(
            "Hint: disable word_boundary; disable exclude_comments; set enclosing_role: \"all\"."
        ),
        "q1 explicit filter priority failed:\n{q1}"
    );
    assert!(
        !q1.contains("case_sensitive: false") && !q1.contains("include_ignored: true"),
        "q1 default tips crowded out explicit filters:\n{q1}"
    );

    // 2) Two explicit filters appear BEFORE default `case_sensitive: false`.
    let q2 = sec(1);
    let pos_path = q2.find("broaden 'path'").expect("broaden path tip");
    let pos_depth = q2
        .find("increase or remove 'max_depth'")
        .expect("max_depth tip");
    let pos_case = q2
        .find("try case_sensitive: false")
        .expect("default case_sensitive tip");
    assert!(
        pos_path < pos_depth && pos_depth < pos_case,
        "q2 explicit filters must precede default tips:\n{q2}"
    );

    // 3-6) Bare directory `glob` (and `type: "glob"` bare dir pattern) emit high-priority dir hints.
    let q3 = sec(2);
    assert!(
        q3.contains("path: \"src\"") && q3.contains("glob: \"src/**\""),
        "q3 missing bare-dir glob hint for src:\n{q3}"
    );
    let q4 = sec(3);
    assert!(
        q4.contains("path: \"crates/foo\"") && q4.contains("glob: \"crates/foo/**\""),
        "q4 missing bare-dir glob hint for crates/foo:\n{q4}"
    );
    let q5 = sec(4);
    assert!(
        q5.contains("path: \"crates/foo\"") && q5.contains("glob: \"crates/foo/**\""),
        "q5 missing bare-dir hint for type=glob crates/foo:\n{q5}"
    );
    let q6 = sec(5);
    assert!(
        q6.contains("path: \"crates/foo\"") && q6.contains("glob: \"foo/**\""),
        "q6 missing bare-dir hint for path=crates glob=foo:\n{q6}"
    );
}

#[tokio::test]
async fn empty_search_exclude_tests_emits_disable_exclude_tests_hint() {
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    let ws = TempWorkspace::new("empty-hint-exclude-tests");
    ws.write_file("src/app.rs", "pub fn prod_only() {}\n");
    ws.write_file("tests/unit.rs", "fn test_only_needle() {}\n");

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let hot_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    for payload in [
        json!({
            "queries": [
                { "type": "text", "pattern": "test_only_needle", "exclude_tests": true }
            ]
        }),
        json!({
            "queries": [
                { "type": "text", "pattern": "test_only_needle", "exclude_tests": true },
                { "type": "text", "pattern": "test_only_needle", "exclude_tests": true, "output_mode": "summary" }
            ]
        }),
    ] {
        let cold = run_batch_search(
            payload.clone(),
            &ws.root,
            ToolRuntimeConfig::default(),
            Arc::clone(&analyzer),
        )
        .await;
        let hot = run_batch_search(payload, &ws.root, hot_cfg, Arc::clone(&analyzer)).await;
        assert!(!cold.is_error, "cold error:\n{}", cold.text);
        assert!(!hot.is_error, "hot error:\n{}", hot.text);
        assert_eq!(hot.text, cold.text, "warm/cold exclude_tests hint mismatch");
        assert!(
            hot.text.contains("(no matches)") && hot.text.contains("disable exclude_tests"),
            "missing disable exclude_tests hint:\n{}",
            hot.text
        );
        let pos_excl = hot
            .text
            .find("disable exclude_tests")
            .expect("disable exclude_tests tip");
        let pos_case = hot
            .text
            .find("try case_sensitive: false")
            .expect("case_sensitive tip");
        assert!(
            pos_excl < pos_case,
            "Tier 1 exclude_tests hint must precede Tier 2 case_sensitive hint:\n{}",
            hot.text
        );
    }

    let unexcluded = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "test_only_needle", "exclude_tests": false }
            ]
        }),
        &ws.root,
        hot_cfg,
        analyzer,
    )
    .await;
    assert!(!unexcluded.is_error, "{}", unexcluded.text);
    assert!(
        unexcluded.text.contains("tests/unit.rs")
            && !unexcluded.text.contains("disable exclude_tests"),
        "{}",
        unexcluded.text
    );
}

#[tokio::test]
async fn empty_search_default_skipped_artifacts_emits_glob_hint_before_include_ignored() {
    use agyrs_core::workspace::WorkspaceEngine;
    use std::sync::OnceLock;

    let ws = TempWorkspace::new("empty-hint-default-noise");
    ws.write_file("src/app.rs", "pub fn prod() {}\n");
    ws.write_file("Cargo.lock", "name = \"LOCK_ONLY_TOKEN\"\n");
    ws.write_file("assets/app.min.js", "const x = 'MIN_ONLY_TOKEN';\n");
    ws.write_file(
        "assets/app.js.map",
        "{\"sourcesContent\":[\"MAP_ONLY_TOKEN\"]}\n",
    );

    static ENGINE: OnceLock<WorkspaceEngine> = OnceLock::new();
    let engine = ENGINE.get_or_init(WorkspaceEngine::new_default);
    let hot_cfg = ToolRuntimeConfig::default().with_workspace_engine(Some(engine));
    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(NoopAstAnalyzer);

    let artifact_tip =
        "pass glob (e.g. \"*.lock\", \"*.min.*\", \"*.map\") to search default-skipped artifacts";
    let ignored_tip = "set include_ignored: true to search gitignored/build dirs";

    // Single-query path (discover.rs / indexed.rs)
    let single_payload = json!({
        "queries": [{ "type": "text", "pattern": "LOCK_ONLY_TOKEN" }]
    });
    let single_cold = run_batch_search(
        single_payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let single_hot =
        run_batch_search(single_payload, &ws.root, hot_cfg, Arc::clone(&analyzer)).await;
    assert!(!single_cold.is_error, "{}", single_cold.text);
    assert!(!single_hot.is_error, "{}", single_hot.text);
    assert_eq!(single_hot.text, single_cold.text);
    assert!(
        single_hot.text.contains("(no matches)") && single_hot.text.contains(artifact_tip),
        "single-query missing default-skipped artifact hint:\n{}",
        single_hot.text
    );
    assert!(
        single_hot.text.find(artifact_tip) < single_hot.text.find(ignored_tip),
        "artifact hint must precede generic include_ignored tip:\n{}",
        single_hot.text
    );

    // Multi-query batch path (fused.rs / indexed.rs) + suppression when glob/file_type/include_ignored set
    let batch_payload = json!({
        "queries": [
            { "type": "text", "pattern": "LOCK_ONLY_TOKEN" },
            { "type": "text", "pattern": "MIN_ONLY_TOKEN" },
            { "type": "text", "pattern": "MAP_ONLY_TOKEN" },
            { "type": "text", "pattern": "LOCK_ONLY_TOKEN", "glob": "*.rs" },
            { "type": "text", "pattern": "LOCK_ONLY_TOKEN", "file_type": "rs" },
            { "type": "text", "pattern": "LOCK_ONLY_TOKEN", "glob": "*.lock" },
            { "type": "text", "pattern": "MIN_ONLY_TOKEN", "glob": "*.min.*" },
            { "type": "text", "pattern": "MAP_ONLY_TOKEN", "glob": "*.map" }
        ]
    });
    let batch_cold = run_batch_search(
        batch_payload.clone(),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer),
    )
    .await;
    let batch_hot = run_batch_search(batch_payload, &ws.root, hot_cfg, analyzer).await;
    assert!(!batch_cold.is_error, "{}", batch_cold.text);
    assert!(!batch_hot.is_error, "{}", batch_hot.text);
    assert_eq!(batch_hot.text, batch_cold.text);

    let starts: Vec<usize> = (1..=8)
        .map(|i| {
            batch_hot
                .text
                .find(&format!("## Query {i} "))
                .unwrap_or_else(|| panic!("missing ## Query {i} in:\n{}", batch_hot.text))
        })
        .collect();
    let sec = |idx: usize| -> &str {
        let end = starts.get(idx + 1).copied().unwrap_or(batch_hot.text.len());
        &batch_hot.text[starts[idx]..end]
    };

    for (label, s) in [("lock", sec(0)), ("min", sec(1)), ("map", sec(2))] {
        assert!(
            s.contains("(no matches)") && s.contains(artifact_tip),
            "{label} missing default-skipped artifact hint:\n{s}"
        );
        let pos_art = s.find(artifact_tip).expect("artifact tip");
        let pos_ign = s.find(ignored_tip).expect("include_ignored tip");
        assert!(
            pos_art < pos_ign,
            "{label} artifact hint must precede include_ignored:\n{s}"
        );
    }

    for (label, s) in [("explicit-glob", sec(3)), ("explicit-file_type", sec(4))] {
        assert!(
            s.contains("(no matches)") && !s.contains(artifact_tip),
            "{label} must not emit artifact glob hint:\n{s}"
        );
    }

    assert!(sec(5).contains("Cargo.lock"), "{}", sec(5));
    assert!(sec(6).contains("assets/app.min.js"), "{}", sec(6));
    assert!(sec(7).contains("assets/app.js.map"), "{}", sec(7));
}

#[test]
fn aggregate_scan_limits_do_not_claim_max_results_omissions() {
    use crate::parse::types::{FileMatches, OutputMode, TextSearchResult};
    use crate::scan::engine::finalize_text_or_regex_section;

    for mode in [OutputMode::Totals, OutputMode::Summary] {
        let mut query = SearchQuery::new(SearchQueryType::Text, "needle");
        query.output_mode = mode;
        query.max_results = 1;
        let result = TextSearchResult {
            files: vec![FileMatches {
                file: "a.rs".into(),
                abs_path: "a.rs".into(),
                lines: Vec::new(),
                count: 2,
                source_rev: String::new(),
            }],
            total_matches: 2,
            truncated: true,
            discovery_truncated: true,
            ..Default::default()
        };
        let section = finalize_text_or_regex_section(
            &query,
            "needle".into(),
            result,
            Default::default(),
            &NoopAstAnalyzer,
            &Default::default(),
            Default::default(),
        );
        assert!(section.text.contains("incomplete scan; lower bound"));
        let state = section.coverage.metadata();
        assert_eq!(state["reasons"], json!(["discovery_limit"]), "{state}");
        assert_eq!(state["results_omitted"], false);
    }
}

#[tokio::test]
async fn output_mode_totals_emits_compact_single_line_aggregates_and_fuses_literal_counts() {
    use crate::parse::types::OutputMode;
    use crate::scan::literal_counts::LiteralCounts;

    let ws = TempWorkspace::new("totals-mode");
    ws.write_file("src/a.rs", "alpha beta\nalpha gamma\n");
    ws.write_file("src/b.rs", "alpha\nbeta beta\n");
    ws.write_file("src/c.rs", "gamma\n");

    let mut q_alpha = SearchQuery::new(SearchQueryType::Text, "alpha");
    q_alpha.output_mode = OutputMode::Totals;
    let mut q_beta = SearchQuery::new(SearchQueryType::Text, "beta");
    q_beta.output_mode = OutputMode::Totals;

    // Verify LiteralCounts fuses Summary and Totals queries too.
    assert!(LiteralCounts::build([&q_alpha, &q_beta].into_iter()).is_some());
    let mut q_sum_a = q_alpha.clone();
    q_sum_a.output_mode = OutputMode::Summary;
    let mut q_sum_b = q_beta.clone();
    q_sum_b.output_mode = OutputMode::Summary;
    assert!(LiteralCounts::build([&q_sum_a, &q_sum_b].into_iter()).is_some());

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "alpha", "output_mode": "totals" },
                { "type": "text", "pattern": "beta", "output_mode": "totals" },
                { "type": "text", "pattern": "never_exists_xyz", "output_mode": "totals" },
                { "type": "glob", "pattern": "**/*.rs", "output_mode": "totals", "max_results": 1 },
                { "type": "regex", "pattern": "^beta", "output_mode": "totals" },
                { "type": "text", "pattern": "absent", "output_mode": "totals",
                  "enclosing": true, "enclosing_role": "ref" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("Total: 3 matches across 2 files"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("Total: 2 matches across 2 files"),
        "{}",
        out.text
    );
    assert!(out.text.contains("(no matches)"), "{}", out.text);
    assert!(
        out.text.contains("Total: 3 files across 1 directory"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("Total: 1 match across 1 file"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("omit enclosing and enclosing_role"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("Top dirs:"), "{}", out.text);
    assert!(!out.text.contains("Top files:"), "{}", out.text);
    assert!(!out.text.contains("Extensions:"), "{}", out.text);
}
