use super::TempWorkspace;
use crate::parse::types::{GlobKind, QueryBudget, sort_by_mtime_desc};
use crate::run_batch_search;
use crate::scan::glob_filter::parse_glob_filter;
use crate::scan::walk::{WalkOptions, walk_files};
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer, ToolRuntimeConfig};
use agyrs_outline::TreeSitterAstAnalyzer;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn explicit_gb18030_and_gbk_decode_utf8_valid_gbk_words_while_preserving_boms() {
    let ws = TempWorkspace::new("gbk-utf8-ambiguous");
    // Both "前一小时" (\xC7\xB0\xD2\xBB\xD0\xA1\xCA\xB1) and "实录" (\xCA\xB5\xC2\xBC)
    // are byte-valid UTF-8 sequences in GBK/GB18030.
    let gbk_bytes = encode_text_buffer("log: 前一小时 实录\n", DetectedEncoding::Gb18030, false);
    assert!(
        std::str::from_utf8(&gbk_bytes).is_ok(),
        "fixture must be byte-valid UTF-8 to exercise GBK/UTF-8 ambiguity"
    );
    ws.write_bytes("src/gbk_valid_utf8.txt", &gbk_bytes);
    ws.write_bytes(
        "src/utf8_bom.txt",
        &encode_text_buffer("前一小时 UTF8_BOM\n", DetectedEncoding::Utf8, true),
    );
    ws.write_bytes(
        "src/utf16le.txt",
        &encode_text_buffer("前一小时 UTF16_BOM\n", DetectedEncoding::Utf16Le, true),
    );
    ws.write_file("src/utf8_nobom.txt", "前一小时 UTF8_NOBOM\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "前一小时", "encoding": "gb18030", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "实录", "encoding": "gbk" },
                { "type": "text", "pattern": "前一小时", "encoding": "auto", "output_mode": "files_with_matches" }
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

    for expected in ["gbk_valid_utf8.txt", "utf8_bom.txt", "utf16le.txt"] {
        assert!(
            q1.contains(expected),
            "explicit gb18030 missing {expected}:\n{q1}"
        );
    }
    assert!(
        !q1.contains("utf8_nobom.txt"),
        "explicit gb18030 should decode BOM-less files as GB18030:\n{q1}"
    );
    assert!(
        q2.contains("src/gbk_valid_utf8.txt") && q2.contains("log: 前一小时 实录"),
        "explicit gbk should decode UTF-8-valid GBK text cleanly:\n{q2}"
    );
    for expected in ["utf8_bom.txt", "utf16le.txt", "utf8_nobom.txt"] {
        assert!(
            q3.contains(expected),
            "auto mode should match UTF-8/UTF-16 file {expected}:\n{q3}"
        );
    }
}

#[tokio::test]
async fn glob_negated_dir_preserves_regular_files_all_kind_trailing_slash_and_wildcard_pruning() {
    let ws = TempWorkspace::new("glob-dir-all-prune");
    ws.write_file("scripts/build", "BUILD_SCRIPT_HIT\n");
    ws.write_file("build/out.js", "BUILD_SCRIPT_HIT\n");
    ws.write_file("pkg/build/artifact.js", "BUILD_SCRIPT_HIT\n");
    ws.write_file("src/app.rs", "BUILD_SCRIPT_HIT\n");
    ws.write_file("crates/alpha/src/lib.rs", "pub fn alpha() {}\n");
    ws.write_file("crates/beta/mod.rs", "pub fn beta() {}\n");
    ws.write_file("docs/crates", "regular file named crates\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "glob", "pattern": "**/*", "glob": "!build/" },
                { "type": "glob", "pattern": "**/*", "kind": "all", "glob": "!build/" },
                { "type": "text", "pattern": "BUILD_SCRIPT_HIT", "glob": "!build/", "output_mode": "files_with_matches" },
                { "type": "glob", "pattern": "crates/", "kind": "all" },
                { "type": "glob", "pattern": "**/*", "kind": "all", "glob": "crates/" },
                { "type": "glob", "pattern": "crates/", "kind": "directory" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let starts: Vec<usize> = (1..=6)
        .map(|i| {
            out.text
                .find(&format!("## Query {i} "))
                .expect("query start")
        })
        .collect();
    let section = |idx: usize| -> &str {
        let start = starts[idx];
        let end = starts.get(idx + 1).copied().unwrap_or(out.text.len());
        &out.text[start..end]
    };

    for (label, s) in [
        ("glob-file", section(0)),
        ("glob-all", section(1)),
        ("text", section(2)),
    ] {
        assert!(
            s.contains("scripts/build"),
            "{label}: !build/ must not exclude regular file scripts/build:\n{s}"
        );
        assert!(s.contains("src/app.rs"), "{label}:\n{s}");
        assert!(
            !s.contains("build/out.js") && !s.contains("pkg/build"),
            "{label}: !build/ must exclude build directories and subtrees:\n{s}"
        );
    }
    assert!(
        !section(1).contains("\nbuild/"),
        "glob-all must exclude build/ directory:\n{}",
        section(1)
    );

    for (label, s) in [("all-pattern", section(3)), ("all-extra-glob", section(4))] {
        assert!(s.contains("crates/\n"), "{label} missing crates/:\n{s}");
        assert!(
            s.contains("crates/alpha/\n")
                && s.contains("crates/alpha/src/lib.rs")
                && s.contains("crates/beta/mod.rs"),
            "{label} dropped subtree entries under crates/:\n{s}"
        );
        assert!(
            !s.contains("docs/crates") && !s.contains("src/app.rs"),
            "{label} matched outside crates/:\n{s}"
        );
    }

    let q_dir = section(5);
    assert!(q_dir.contains("crates/"), "dir-kind:\n{q_dir}");
    assert!(
        !q_dir.contains("crates/alpha") && !q_dir.contains("docs/crates"),
        "dir-kind crates/ should match directory itself only:\n{q_dir}"
    );

    // Wildcard negative patterns (!**/node_modules/**, !**/dist/**, !packages/*/build/**)
    // must register directory prune rules and prevent descending into excluded subtrees.
    let filter = parse_glob_filter(
        Some("!**/node_modules/**,!**/dist/**,!packages/*/build/**"),
        false,
    )
    .expect("parse filter")
    .expect("some filter");
    assert!(filter.excludes_dir("node_modules", None, true));
    assert!(filter.excludes_dir("packages/web/node_modules", None, true));
    assert!(filter.excludes_dir("dist", None, true));
    assert!(filter.excludes_dir("apps/api/dist", None, true));
    assert!(filter.excludes_dir("packages/web/build", None, true));
    assert!(!filter.excludes_dir("packages/web/src", None, true));
    assert!(!filter.excludes_dir("packages/web/nested/build", None, true));

    let ws_prune = TempWorkspace::new("glob-wildcard-prune");
    ws_prune.write_file("src/keep.rs", "pub fn keep() {}\n");
    for i in 0..20 {
        ws_prune.write_file(&format!("packages/app/dist/sub_{i:02}/gen.js"), "x\n");
    }
    let mut tight_budget = QueryBudget::from_timeout_secs(10);
    tight_budget.walk_max_dirs = 10;
    let walk_opts = WalkOptions {
        search_root: &ws_prune.root,
        base_cwd: &ws_prune.root,
        explicit_path: false,
        include_ignored: true,
        include_hidden: false,
        unignored_dirs: HashSet::new(),
        exclude_filters: vec![filter.clone()],
        max_files: 100,
        max_depth: None,
        budget: &tight_budget,
        kind: GlobKind::File,
    };
    let walked = walk_files(&walk_opts, |rel, is_dir| {
        !is_dir && filter.matches_paths(rel, None, is_dir)
    });
    assert!(
        !walked.dirs_truncated,
        "walker descended into !**/dist/** instead of pruning it"
    );
    assert_eq!(walked.files, vec!["src/keep.rs".to_string()]);
}

#[tokio::test]
async fn file_type_and_text_glob_match_uppercase_extensions_case_insensitively() {
    let ws = TempWorkspace::new("case-ext");
    ws.write_file("README.MD", "CaseExtToken upper\n");
    ws.write_file("docs/NOTES.Md", "CaseExtToken mixed\n");
    ws.write_file("docs/guide.md", "CaseExtToken lower\n");
    ws.write_file("src/code.RS", "const CaseExtToken: usize = 1;\n");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "CaseExtToken", "file_type": "md", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "CaseExtToken", "glob": "*.md", "output_mode": "files_with_matches" },
                { "type": "regex", "pattern": "CaseExt\\w+", "glob": "*.md", "output_mode": "files_with_matches" },
                { "type": "glob", "pattern": "**/*", "file_type": "md" },
                { "type": "text", "pattern": "CaseExtToken", "file_type": "rs", "output_mode": "files_with_matches" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let starts: Vec<usize> = (1..=5)
        .map(|i| {
            out.text
                .find(&format!("## Query {i} "))
                .expect("query start")
        })
        .collect();
    let section = |idx: usize| -> &str {
        let start = starts[idx];
        let end = starts.get(idx + 1).copied().unwrap_or(out.text.len());
        &out.text[start..end]
    };

    for (label, s) in [
        ("text-file_type", section(0)),
        ("text-glob", section(1)),
        ("regex-glob", section(2)),
        ("glob-file_type", section(3)),
    ] {
        assert!(
            s.contains("README.MD") && s.contains("docs/NOTES.Md") && s.contains("docs/guide.md"),
            "{label} missed uppercase/mixed-case .md files:\n{s}"
        );
        assert!(!s.contains("src/code.RS"), "{label} leaked .RS:\n{s}");
    }
    assert!(
        section(4).contains("src/code.RS"),
        "text file_type=rs missed uppercase .RS:\n{}",
        section(4)
    );
}

#[tokio::test]
async fn content_truncation_and_omitted_probe_preserve_skip_counts() {
    let ws = TempWorkspace::new("probe-skips");
    for i in 0..70 {
        ws.write_file(&format!("src/f_{i:02}.txt"), "PROBE_SKIP_TOKEN line\n");
    }
    let huge_body = "a".repeat(crate::parse::types::DIR_SEARCH_MAX_FILE_BYTES + 1);
    // f_10_huge.txt lands inside the first 64-file chunk after max_results=2 truncates;
    // zzz_probe_huge.txt lands past offset 64 inside probe_omitted_content_files.
    ws.write_file("src/f_10_huge.txt", &huge_body);
    ws.write_file("src/zzz_probe_huge.txt", &huge_body);

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "PROBE_SKIP_TOKEN", "max_results": 2 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    assert!(
        out.text
            .contains("[incomplete scan: 2 oversized; matches are a lower bound]"),
        "missing oversized count from truncated chunk and omitted probe:\n{}",
        out.text
    );
    assert!(
        out.text.contains("skipped 2 oversized files (>8 MiB)"),
        "missing oversized skip note:\n{}",
        out.text
    );
    assert!(
        out.text.contains("src/f_10_huge.txt") && out.text.contains("src/zzz_probe_huge.txt"),
        "missing oversized file samples:\n{}",
        out.text
    );
    assert!(
        out.text.contains("70 files total (68 omitted)"),
        "expected exact matched file count alongside skips:\n{}",
        out.text
    );
}

fn require_or_skip_symlink(res: std::io::Result<()>, context: &str) -> bool {
    let err = match res {
        Ok(()) => return true,
        Err(err) => err,
    };
    let require = agyrs_core::env_flags::env_var_is_truthy("CI")
        || agyrs_core::env_flags::env_var_is_truthy("AGYRS_REQUIRE_SYMLINKS");
    let is_win_priv_err =
        err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(1314);
    assert!(
        !require && is_win_priv_err,
        "{context}: symlink creation failed: {err}"
    );
    eprintln!("[SKIP] {context}: unprivileged Windows symlink creation unavailable ({err})");
    false
}

#[test]
fn sort_by_mtime_follows_symlink_target_mtime() {
    let ws = TempWorkspace::new("mtime-symlink");
    let old_target = ws.write_file("target_old.txt", "old target\n");
    std::thread::sleep(Duration::from_millis(40));
    ws.write_file("z_regular_newer.txt", "newer regular\n");
    std::thread::sleep(Duration::from_millis(40));

    let link_path = ws.root.join("a_link_to_old.txt");
    let link_res = std::os::windows::fs::symlink_file(&old_target, &link_path);

    if !require_or_skip_symlink(link_res, "sort_by_mtime_follows_symlink_target_mtime") {
        // Unprivileged Windows environments without Developer Mode cannot create symlinks;
        // still verify basic ordering on regular files.
        let mut basic = vec![
            "target_old.txt".to_string(),
            "z_regular_newer.txt".to_string(),
        ];
        sort_by_mtime_desc(&mut basic, |n| ws.root.join(n), String::as_str, None);
        assert_eq!(basic[0], "z_regular_newer.txt");
        return;
    }

    // Broken symlink must not panic (falls back to symlink_metadata).
    let broken_path = ws.root.join("m_broken_link.txt");
    std::os::windows::fs::symlink_file(ws.root.join("missing.txt"), &broken_path)
        .expect("create broken symlink");

    let mut items = vec![
        "a_link_to_old.txt".to_string(),
        "z_regular_newer.txt".to_string(),
        "m_broken_link.txt".to_string(),
    ];
    sort_by_mtime_desc(&mut items, |n| ws.root.join(n), String::as_str, None);

    // Pre-cancelled token skips metadata calls completely.
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let stat_calls = std::sync::atomic::AtomicUsize::new(0);
    let mut cancelled_items = vec!["a.txt".to_string(), "b.txt".to_string()];
    sort_by_mtime_desc(
        &mut cancelled_items,
        |n| {
            stat_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            ws.root.join(n)
        },
        String::as_str,
        Some(&cancelled),
    );
    assert_eq!(
        stat_calls.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "cancelled sort_by_mtime_desc must not invoke metadata lookup"
    );

    let pos_regular = items
        .iter()
        .position(|n| n == "z_regular_newer.txt")
        .expect("regular file");
    let pos_link = items
        .iter()
        .position(|n| n == "a_link_to_old.txt")
        .expect("symlink");
    assert!(
        pos_regular < pos_link,
        "symlink should sort by its older target mtime, not newer symlink inode time: {items:?}"
    );
}

#[tokio::test]
async fn multiline_noise_filters_each_hit_on_a_dense_mixed_line() {
    let ws = TempWorkspace::new("multiline-dense-noise");
    let strings = r#""needle", "#.repeat(128);
    ws.write_file(
        "lib.rs",
        &format!("fn demo() {{ let _ = [{strings}needle(), {strings}]; }}\n"),
    );
    let queries = ["count", "summary", "totals"].map(|mode| {
        json!({
            "type":"regex", "pattern":"needle", "multiline":true,
            "output_mode":mode, "exclude_strings":true
        })
    });
    let out = run_batch_search(
        json!({"queries": queries}),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("lib.rs: 1 matches"), "{}", out.text);
    assert_eq!(
        out.text.matches("Total: 1 match").count(),
        2,
        "{}",
        out.text
    );
    assert_eq!(
        out.text.matches("filtered 256 noise").count(),
        3,
        "{}",
        out.text
    );
}

#[tokio::test]
async fn excluded_regex_hits_cannot_turn_a_reference_into_a_definition() {
    let ws = TempWorkspace::new("multiline-noise-role");
    ws.write_file("lib.rs", "fn demo() { needle(); let _ = \"demo!\"; }\n");
    let queries = [true, false].map(|multiline| {
        json!({
            "type":"regex", "pattern":"needle|demo!", "multiline":multiline,
            "enclosing_role":"ref", "exclude_strings":true
        })
    });
    let out = run_batch_search(
        json!({"queries":queries}),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::new(TreeSitterAstAnalyzer),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(out.text.matches("needle()").count(), 2, "{}", out.text);
}

#[tokio::test]
async fn real_treesitter_multiline_multi_match_exclude_strings_and_comments() {
    let ws = TempWorkspace::new("ts-multiline-noise");
    ws.write_file(
        "src/multi.rs",
        concat!(
            "fn demo() {\n",
            "    let a = \"needle\"; let b = needle();\n",
            "    let c = \"needle\"; // needle\n",
            "    let d = /* needle */ needle();\n",
            "    // only needle in comment\n",
            "    let e = \"only needle in string\";\n",
            "}\n",
        ),
    );
    ws.write_file(
        "src/multi.ts",
        concat!(
            "export function run() {\n",
            "  const x = \"foo\" + foo();\n",
            "  const y = \"foo\"; // foo\n",
            "}\n",
        ),
    );

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "regex", "pattern": "needle", "path": "src/multi.rs", "multiline": true, "exclude_strings": true },
                { "type": "regex", "pattern": "needle", "path": "src/multi.rs", "multiline": true, "exclude_comments": true },
                { "type": "regex", "pattern": "needle", "path": "src/multi.rs", "multiline": true, "exclude_strings": true, "exclude_comments": true },
                { "type": "regex", "pattern": "foo", "path": "src/multi.ts", "multiline": true, "exclude_strings": true, "exclude_comments": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let starts: Vec<usize> = (1..=4)
        .map(|i| {
            out.text
                .find(&format!("## Query {i} "))
                .expect("query start")
        })
        .collect();
    let section = |idx: usize| -> &str {
        let start = starts[idx];
        let end = starts.get(idx + 1).copied().unwrap_or(out.text.len());
        &out.text[start..end]
    };

    let q1 = section(0);
    assert!(q1.contains("(filtered 1 noise)"), "q1:\n{q1}");
    assert!(
        q1.contains("let a = \"needle\"; let b = needle();"),
        "q1:\n{q1}"
    );
    assert!(q1.contains("let c = \"needle\"; // needle"), "q1:\n{q1}");
    assert!(!q1.contains("only needle in string"), "q1:\n{q1}");

    let q2 = section(1);
    assert!(q2.contains("(filtered 1 noise)"), "q2:\n{q2}");
    assert!(q2.contains("let d = /* needle */ needle();"), "q2:\n{q2}");
    assert!(!q2.contains("only needle in comment"), "q2:\n{q2}");

    let q3 = section(2);
    assert!(q3.contains("(filtered 3 noise)"), "q3:\n{q3}");
    assert!(
        q3.contains("let a = \"needle\"; let b = needle();"),
        "q3:\n{q3}"
    );
    assert!(q3.contains("let d = /* needle */ needle();"), "q3:\n{q3}");
    assert!(!q3.contains("let c ="), "q3:\n{q3}");
    assert!(!q3.contains("only needle in comment"), "q3:\n{q3}");
    assert!(!q3.contains("only needle in string"), "q3:\n{q3}");

    let q4 = section(3);
    assert!(q4.contains("(filtered 1 noise)"), "q4:\n{q4}");
    assert!(q4.contains("const x = \"foo\" + foo();"), "q4:\n{q4}");
    assert!(!q4.contains("const y ="), "q4:\n{q4}");
}

#[tokio::test]
async fn real_treesitter_enclosing_role_def_with_syntactic_regex_and_attributes() {
    let ws = TempWorkspace::new("ts-enclosing-def-regex");
    ws.write_file(
        "src/defs.rs",
        concat!(
            "#[inline]\n",
            "pub fn foo(x: i32) -> i32 {\n",
            "    bar(x)\n",
            "}\n",
            "\n",
            "pub struct MyConfig {\n",
            "    pub value: i32,\n",
            "}\n",
            "\n",
            "pub fn bar(foo: i32) -> i32 {\n",
            "    // fn foo in comment\n",
            "    let s = \"fn foo\";\n",
            "    foo + 1\n",
            "}\n",
            "\n",
            "pub fn foobar() -> i32 {\n",
            "    foo(1)\n",
            "}\n",
        ),
    );
    ws.write_file(
        "src/service.ts",
        concat!(
            "export class UserService {\n",
            "  handleRequest(id: string) {\n",
            "    return id;\n",
            "  }\n",
            "}\n",
            "export function runService(svc: UserService) {\n",
            "  return svc.handleRequest(\"class UserService\");\n",
            "}\n",
        ),
    );

    let analyzer: Arc<dyn AstAnalyzer> = Arc::new(TreeSitterAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "regex", "pattern": "fn\\s+foo", "path": "src/defs.rs", "enclosing_role": "def", "exclude_comments": true, "exclude_strings": true },
                { "type": "regex", "pattern": "struct\\s+MyConfig", "path": "src/defs.rs", "enclosing_role": "def" },
                { "type": "regex", "pattern": "class\\s+UserService", "path": "src/service.ts", "enclosing_role": "def", "exclude_strings": true },
                { "type": "text", "pattern": "foo", "path": "src/defs.rs", "enclosing_role": "def", "exclude_comments": true, "exclude_strings": true }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let starts: Vec<usize> = (1..=4)
        .map(|i| {
            out.text
                .find(&format!("## Query {i} "))
                .expect("query start")
        })
        .collect();
    let section = |idx: usize| -> &str {
        let start = starts[idx];
        let end = starts.get(idx + 1).copied().unwrap_or(out.text.len());
        &out.text[start..end]
    };

    let q1 = section(0);
    assert!(
        q1.contains("(1 def, 0 ref; filtered 1 ref, 2 noise)"),
        "syntactic regex fn\\s+foo should match foo def and reject foobar:\n{q1}"
    );
    assert!(q1.contains("[def fn foo L1-L4]"), "q1:\n{q1}");
    assert!(
        !q1.contains("foobar"),
        "q1 should not classify foobar as foo def:\n{q1}"
    );

    let q2 = section(1);
    assert!(q2.contains("(1 def, 0 ref)"), "q2:\n{q2}");
    assert!(q2.contains("[def struct MyConfig L6-L8]"), "q2:\n{q2}");

    let q3 = section(2);
    assert!(q3.contains("(1 def, 0 ref; filtered 1 noise)"), "q3:\n{q3}");
    assert!(q3.contains("[def class UserService L1-L5]"), "q3:\n{q3}");

    let q4 = section(3);
    assert!(q4.contains("[def fn foo L1-L4]"), "q4:\n{q4}");
    assert!(
        !q4.contains("pub fn bar") && !q4.contains("pub fn foobar"),
        "param/substring on decl_line must not classify as def:\n{q4}"
    );
}
