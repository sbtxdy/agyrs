//! Regression & feature tests for external path display (Bug #4), dual-base `path`+`glob`
//! matching & dir pruning (Bug #5), mixed-encoding auto/explicit decoding (Bug #15),
//! `[Base]`-aligned adaptive `omitted dirs` (Bug #18), and `content`-mode total/dir distribution (NF2).

use super::TempWorkspace;
use crate::parse::types::abs_posix_display;
use crate::run_batch_search;
use agyrs_core::encoding::{DetectedEncoding, encode_text_buffer};
use agyrs_core::paths::canonicalize_best_effort;
use agyrs_core::{AstAnalyzer, NoopAstAnalyzer, ToolRuntimeConfig};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn external_path_dir_preserves_subdirs_with_single_base_header_across_all_modes() {
    let ws_cwd = TempWorkspace::new("ext-dir-cwd");
    let ws_other = TempWorkspace::new("ext-dir-other");
    ws_other.write_file("src/ast/mod.rs", "pub fn ext_needle() {}\n");
    ws_other.write_file("src/parse/mod.rs", "pub fn ext_needle() {}\n");
    ws_other.write_file("src/render/mod.rs", "pub fn ext_needle() {}\n");
    ws_other.write_file("src/scan/mod.rs", "pub fn ext_needle() {}\n");
    ws_other.write_file("deep/pkg/core/a.rs", "pub const DEEP_EXT: usize = 1;\n");
    ws_other.write_file("deep/pkg/core/b.rs", "pub const DEEP_EXT: usize = 2;\n");
    ws_other.write_file("deep/pkg/core/c.rs", "pub const DEEP_EXT: usize = 3;\n");

    let ext_src = ws_other.root.join("src");
    let ext_src_str = ext_src.to_string_lossy().to_string();
    let ext_root_str = ws_other.root.to_string_lossy().to_string();
    // TEMP can contain an 8.3 alias on Windows. Keep the raw query paths
    // and derive the expected long names independently from the filesystem.
    let expected_root = abs_posix_display(&canonicalize_best_effort(&ws_other.root));
    let expected_src_base = format!("[Base: \"{expected_root}/src\"]");
    let expected_deep_base = format!("[Base: \"{expected_root}/deep/pkg/core\"]");

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "ext_needle", "path": ext_src_str },
                { "type": "text", "pattern": "ext_needle", "path": ext_src_str, "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "ext_needle", "path": ext_src_str, "output_mode": "count" },
                { "type": "text", "pattern": "ext_needle", "path": ext_src_str, "output_mode": "summary" },
                { "type": "glob", "pattern": "**/*.rs", "path": ext_src_str },
                { "type": "text", "pattern": "DEEP_EXT", "path": ext_root_str, "output_mode": "files_with_matches" }
            ]
        }),
        &ws_cwd.root,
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

    for (label, section) in [("content", q1), ("files", q2), ("count", q3), ("glob", q5)] {
        assert_eq!(
            section.matches("[Base: ").count(),
            1,
            "{label} should emit exactly one [Base] header:\n{section}"
        );
        assert!(section.contains(&expected_src_base), "{label}:\n{section}");
        assert!(section.contains("ast/mod.rs"), "{label}:\n{section}");
        assert!(section.contains("parse/mod.rs"), "{label}:\n{section}");
        assert!(section.contains("render/mod.rs"), "{label}:\n{section}");
        assert!(section.contains("scan/mod.rs"), "{label}:\n{section}");
    }

    assert_eq!(q4.matches("[Base: ").count(), 1, "summary:\n{q4}");
    assert!(q4.contains(&expected_src_base), "summary:\n{q4}");
    assert!(
        q4.contains("Total: 4 matches across 4 files"),
        "summary:\n{q4}"
    );
    assert!(q4.contains("ast/mod.rs (1)"), "summary:\n{q4}");

    assert_eq!(q6.matches("[Base: ").count(), 1, "deep-merge:\n{q6}");
    assert!(q6.contains(&expected_deep_base), "deep-merge:\n{q6}");
    assert!(
        q6.contains("\na.rs\n") && q6.contains("\nb.rs\n") && q6.contains("\nc.rs"),
        "deep-merge should strip common sub-prefix:\n{q6}"
    );
    assert!(!q6.contains("deep/pkg/core/a.rs"), "deep-merge:\n{q6}");

    // Verify budget-packed content mode also preserves a single external [Base] header.
    let mut padded = String::new();
    for i in 0..20 {
        padded.push_str(&format!(
            "let row_{i:02} = ext_needle(); // padding to force budget pack\n"
        ));
    }
    ws_other.write_file("src/ast/mod.rs", &padded);
    ws_other.write_file("src/parse/mod.rs", &padded);

    let tight_cfg = ToolRuntimeConfig {
        inline_max_bytes: 900,
        call_timeout_secs: 30,
        ..ToolRuntimeConfig::default()
    };
    let packed = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "ext_needle", "path": ext_src_str, "max_results": 80 }
            ]
        }),
        &ws_cwd.root,
        tight_cfg,
        analyzer,
    )
    .await;

    assert!(!packed.is_error, "unexpected error: {}", packed.text);
    assert!(packed.text.len() <= tight_cfg.inline_max_bytes);
    assert_eq!(packed.text.matches("[Base: ").count(), 1, "{}", packed.text);
    assert!(packed.text.contains(&expected_src_base), "{}", packed.text);
    assert!(packed.text.contains("ast/mod.rs"), "{}", packed.text);
}

#[tokio::test]
async fn external_path_single_file_displays_full_posix_path() {
    let ws_cwd = TempWorkspace::new("ext-file-cwd");
    let ws_other = TempWorkspace::new("ext-file-other");
    let ext_file = ws_other.write_file("sub/nested/target.rs", "pub fn solo_hit() {}\n");
    let ext_file_str = ext_file.to_string_lossy().to_string();
    let expected_posix = abs_posix_display(&canonicalize_best_effort(&ext_file));

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "solo_hit", "path": ext_file_str },
                { "type": "text", "pattern": "solo_hit", "path": ext_file_str, "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "solo_hit", "path": ext_file_str, "output_mode": "summary" },
                { "type": "glob", "pattern": "*.rs", "path": ext_file_str }
            ]
        }),
        &ws_cwd.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let q1_start = out.text.find("## Query 1 ").expect("q1");
    let q2_start = out.text.find("## Query 2 ").expect("q2");
    let q3_start = out.text.find("## Query 3 ").expect("q3");
    let q4_start = out.text.find("## Query 4 ").expect("q4");
    let sections = [
        ("content", &out.text[q1_start..q2_start]),
        ("files", &out.text[q2_start..q3_start]),
        ("summary", &out.text[q3_start..q4_start]),
        ("glob", &out.text[q4_start..]),
    ];

    for (label, section) in sections {
        assert!(
            section.contains(&expected_posix),
            "{label} should display full POSIX path instead of bare filename:\n{section}"
        );
    }
}

#[tokio::test]
async fn path_and_glob_match_both_cwd_and_search_root_bases_with_dir_pruning() {
    let ws = TempWorkspace::new("path-glob-dual-base");
    ws.write_file(
        "src/子目录/中文.ts",
        "export function greet() { return 'cn'; }\n",
    );
    ws.write_file(
        "src/keep/app.ts",
        "export function greet() { return 'keep'; }\n",
    );
    ws.write_file(
        "src/ignored/skip.ts",
        "export function greet() { return 'skip'; }\n",
    );
    ws.write_file(
        "src/ignored/deep/nested.ts",
        "export function greet() { return 'nested'; }\n",
    );
    ws.write_file(
        "tests/other.ts",
        "export function greet() { return 'other'; }\n",
    );

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "greet", "path": "src", "glob": "src/**/*.ts", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "greet", "path": "src", "glob": "**/*.ts", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "greet", "path": "src", "glob": "!src/ignored/", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "greet", "path": "src", "glob": "!ignored/", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "greet", "path": "src", "glob": "src/**/*.ts,!ignored/", "output_mode": "files_with_matches" },
                { "type": "glob", "pattern": "src/**/*.ts", "path": "src", "glob": "!src/ignored/" },
                { "type": "glob", "pattern": "**/*", "kind": "directory", "path": "src", "glob": "!src/ignored/" },
                { "type": "text", "pattern": "greet", "path": "src/keep/app.ts", "glob": "src/**/*.ts", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "greet", "path": "src/keep/app.ts", "glob": "!src/keep/", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "greet", "path": "src", "glob": "tests/**/*.ts", "output_mode": "files_with_matches" }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;

    assert!(!out.is_error, "unexpected error: {}", out.text);
    let starts: Vec<usize> = (1..=10)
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

    for (label, s) in [("cwd-prefixed", section(0)), ("root-rel", section(1))] {
        assert!(s.contains("src/子目录/中文.ts"), "{label}:\n{s}");
        assert!(s.contains("src/keep/app.ts"), "{label}:\n{s}");
        assert!(s.contains("src/ignored/skip.ts"), "{label}:\n{s}");
        assert!(!s.contains("tests/other.ts"), "{label}:\n{s}");
    }

    for (label, s) in [
        ("neg-cwd-prefixed", section(2)),
        ("neg-root-rel", section(3)),
        ("mixed-pos-neg", section(4)),
        ("glob-file-neg", section(5)),
    ] {
        assert!(s.contains("src/子目录/中文.ts"), "{label}:\n{s}");
        assert!(s.contains("src/keep/app.ts"), "{label}:\n{s}");
        assert!(!s.contains("src/ignored"), "{label} leaked ignored:\n{s}");
        assert!(!s.contains("tests/other.ts"), "{label}:\n{s}");
    }

    let dir_sec = section(6);
    assert!(dir_sec.contains("src/keep/"), "dir:\n{dir_sec}");
    assert!(dir_sec.contains("src/子目录/"), "dir:\n{dir_sec}");
    assert!(
        !dir_sec.contains("src/ignored"),
        "dir pruning failed for !src/ignored/:\n{dir_sec}"
    );

    assert!(
        section(7).contains("src/keep/app.ts"),
        "file-pos:\n{}",
        section(7)
    );
    assert!(
        section(8).contains("(no matches)"),
        "file-neg:\n{}",
        section(8)
    );
    assert!(
        section(9).contains("(no matches)")
            && section(9).contains("targets paths outside path \"src\""),
        "mismatch-hint:\n{}",
        section(9)
    );
}

#[tokio::test]
async fn mixed_encoding_repo_auto_and_explicit_gb18030_preserve_all_encodings() {
    let ws = TempWorkspace::new("mixed-encodings");
    ws.write_file("src/utf8.txt", "login UTF8_MARK 中文搜索\n");
    ws.write_bytes(
        "src/utf8_bom.txt",
        &encode_text_buffer(
            "login UTF8BOM_MARK 中文搜索\n",
            DetectedEncoding::Utf8,
            true,
        ),
    );
    ws.write_bytes(
        "src/utf16le.txt",
        &encode_text_buffer(
            "login UTF16LE_MARK 中文搜索\n",
            DetectedEncoding::Utf16Le,
            true,
        ),
    );
    ws.write_bytes(
        "src/utf16be.txt",
        &encode_text_buffer(
            "login UTF16BE_MARK 中文搜索\n",
            DetectedEncoding::Utf16Be,
            true,
        ),
    );
    ws.write_bytes(
        "src/gbk.txt",
        &encode_text_buffer(
            "login GBK_MARK 中文搜索\n",
            DetectedEncoding::Gb18030,
            false,
        ),
    );
    ws.write_bytes("src/lossy.txt", b"login LOSSY_MARK \x80\xFF\n");
    ws.write_bytes("src/binary.bin", b"\x89PNG\r\n\x1a\n\x00\x00login\x00");
    ws.write_bytes(
        "src/bomless_u16le.txt",
        &encode_text_buffer("BOMLESS_U16_HIT\n", DetectedEncoding::Utf16Le, false),
    );

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "中文搜索", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "login", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "中文搜索", "encoding": "gb18030", "output_mode": "files_with_matches" },
                { "type": "text", "pattern": "UTF16LE_MARK", "path": "src/utf16le.txt", "encoding": "gb18030" },
                { "type": "text", "pattern": "BOMLESS_U16_HIT", "path": "src/bomless_u16le.txt", "encoding": "utf-16le" },
                { "type": "text", "pattern": "UTF8_MARK", "encoding": "utf-8" }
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

    let q_auto_cjk = section(0);
    for expected in [
        "src/utf8.txt",
        "src/utf8_bom.txt",
        "src/utf16le.txt",
        "src/utf16be.txt",
        "src/gbk.txt",
    ] {
        assert!(
            q_auto_cjk.contains(expected),
            "auto-cjk missing {expected}:\n{q_auto_cjk}"
        );
    }
    assert!(
        !q_auto_cjk.contains("[incomplete scan:") && !q_auto_cjk.contains("skipped"),
        "auto-cjk should not falsely skip files:\n{q_auto_cjk}"
    );

    let q_auto_ascii = section(1);
    for expected in [
        "src/utf8.txt",
        "src/utf8_bom.txt",
        "src/utf16le.txt",
        "src/utf16be.txt",
        "src/gbk.txt",
        "src/lossy.txt",
    ] {
        assert!(
            q_auto_ascii.contains(expected),
            "auto-ascii missing {expected}:\n{q_auto_ascii}"
        );
    }
    assert!(
        !q_auto_ascii.contains("binary.bin"),
        "binary leaked:\n{q_auto_ascii}"
    );
    assert!(
        !q_auto_ascii.contains("[incomplete scan:"),
        "auto-ascii should not report incomplete scan:\n{q_auto_ascii}"
    );

    let q_gb_cjk = section(2);
    for expected in [
        "src/utf8_bom.txt",
        "src/utf16le.txt",
        "src/utf16be.txt",
        "src/gbk.txt",
    ] {
        assert!(
            q_gb_cjk.contains(expected),
            "gb18030 mode dropped {expected}:\n{q_gb_cjk}"
        );
    }
    assert!(
        !q_gb_cjk.contains("src/utf8.txt"),
        "explicit gb18030 must decode BOM-less files as GB18030 rather than UTF-8:\n{q_gb_cjk}"
    );

    let q_single_u16 = section(3);
    assert!(
        q_single_u16.contains("UTF16LE_MARK"),
        "single-file UTF-16LE BOM should not be misclassified as binary under gb18030:\n{q_single_u16}"
    );

    let q_bomless = section(4);
    assert!(
        q_bomless.contains("BOMLESS_U16_HIT"),
        "explicit utf-16le must still decode BOM-less UTF-16LE:\n{q_bomless}"
    );

    let q_strict_utf8 = section(5);
    assert!(
        q_strict_utf8.contains("src/utf8.txt"),
        "strict-utf8:\n{q_strict_utf8}"
    );
    assert!(
        q_strict_utf8.contains("non-UTF-8"),
        "strict utf-8 should still report non-UTF-8 skip note:\n{q_strict_utf8}"
    );
}

#[tokio::test]
async fn omitted_dirs_aligns_with_base_and_drills_down_adaptively() {
    let analyzer = Arc::new(NoopAstAnalyzer);

    // Case A: omitted files escape [Base] -> explicitly label `(from cwd)`.
    let ws_escape = TempWorkspace::new("omitted-escape-base");
    ws_escape.write_file(
        "crates/agyrs-analyze/src/a1.rs",
        "const OM_HIT: usize = 1;\n",
    );
    ws_escape.write_file(
        "crates/agyrs-analyze/src/a2.rs",
        "const OM_HIT: usize = 2;\n",
    );
    ws_escape.write_file(
        "crates/agyrs-analyze/src/a3.rs",
        "const OM_HIT: usize = 3;\n",
    );
    ws_escape.write_file("crates/agyrs-edits/src/e1.rs", "const OM_HIT: usize = 4;\n");
    ws_escape.write_file("crates/agyrs-edits/src/e2.rs", "const OM_HIT: usize = 5;\n");
    ws_escape.write_file("tests/integration.rs", "const OM_HIT: usize = 6;\n");

    let out_escape = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "OM_HIT", "output_mode": "files_with_matches", "max_results": 3 }
            ]
        }),
        &ws_escape.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(!out_escape.is_error, "{}", out_escape.text);
    assert!(
        out_escape
            .text
            .contains("[Base: \"crates/agyrs-analyze/src\"]"),
        "{}",
        out_escape.text
    );
    assert!(
        out_escape
            .text
            .contains("omitted dirs (from cwd): crates/ (2), tests/ (1)"),
        "expected cwd-labeled omitted dirs when escaping Base:\n{}",
        out_escape.text
    );

    // Case B: all omitted files remain under [Base] -> strip Base and label `(under Base)`.
    let ws_under = TempWorkspace::new("omitted-under-base");
    ws_under.write_file(
        "crates/agyrs-analyze/src/a_one/f1.rs",
        "const OM_HIT: usize = 1;\n",
    );
    ws_under.write_file(
        "crates/agyrs-analyze/src/a_two/f2.rs",
        "const OM_HIT: usize = 2;\n",
    );
    ws_under.write_file(
        "crates/agyrs-analyze/src/a_two/f3.rs",
        "const OM_HIT: usize = 3;\n",
    );
    ws_under.write_file(
        "crates/agyrs-analyze/src/dep_graph/g1.rs",
        "const OM_HIT: usize = 4;\n",
    );
    ws_under.write_file(
        "crates/agyrs-analyze/src/dep_graph/g2.rs",
        "const OM_HIT: usize = 5;\n",
    );
    ws_under.write_file(
        "crates/agyrs-analyze/src/diff_impact/d1.rs",
        "const OM_HIT: usize = 6;\n",
    );

    let out_under = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "OM_HIT", "output_mode": "files_with_matches", "max_results": 3 }
            ]
        }),
        &ws_under.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(!out_under.is_error, "{}", out_under.text);
    assert!(
        out_under
            .text
            .contains("[Base: \"crates/agyrs-analyze/src\"]"),
        "{}",
        out_under.text
    );
    assert!(
        out_under
            .text
            .contains("omitted dirs (under Base): dep_graph/ (2), diff_impact/ (1)"),
        "expected Base-relative omitted dirs:\n{}",
        out_under.text
    );

    // Case C: all omitted files fall into single top-level `crates/` -> adaptively drill down.
    let ws_drill = TempWorkspace::new("omitted-adaptive-drill");
    ws_drill.write_file("alpha.rs", "const DRILL_HIT: usize = 0;\n");
    ws_drill.write_file(
        "crates/agyrs-search/src/s1.rs",
        "const DRILL_HIT: usize = 1;\n",
    );
    ws_drill.write_file(
        "crates/agyrs-search/src/s2.rs",
        "const DRILL_HIT: usize = 2;\n",
    );
    ws_drill.write_file(
        "crates/agyrs-search/src/s3.rs",
        "const DRILL_HIT: usize = 3;\n",
    );
    ws_drill.write_file(
        "crates/agyrs-outline/src/o1.rs",
        "const DRILL_HIT: usize = 4;\n",
    );
    ws_drill.write_file(
        "crates/agyrs-outline/src/o2.rs",
        "const DRILL_HIT: usize = 5;\n",
    );

    let out_drill = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "DRILL_HIT", "output_mode": "files_with_matches", "max_results": 1 },
                { "type": "glob", "pattern": "**/*.rs", "max_results": 1 }
            ]
        }),
        &ws_drill.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;
    assert!(!out_drill.is_error, "{}", out_drill.text);
    assert!(
        out_drill
            .text
            .contains("omitted dirs: crates/agyrs-search/ (3), crates/agyrs-outline/ (2)"),
        "expected adaptive drill-down below crates/:\n{}",
        out_drill.text
    );

    // Case D: single deep branch drills all the way to the leaf directory.
    let ws_leaf = TempWorkspace::new("omitted-leaf-drill");
    ws_leaf.write_file("alpha.rs", "const LEAF_HIT: usize = 0;\n");
    ws_leaf.write_file(
        "crates/agyrs-search/src/scan/a.rs",
        "const LEAF_HIT: usize = 1;\n",
    );
    ws_leaf.write_file(
        "crates/agyrs-search/src/scan/b.rs",
        "const LEAF_HIT: usize = 2;\n",
    );

    let out_leaf = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "LEAF_HIT", "output_mode": "files_with_matches", "max_results": 1 }
            ]
        }),
        &ws_leaf.root,
        ToolRuntimeConfig::default(),
        analyzer,
    )
    .await;
    assert!(!out_leaf.is_error, "{}", out_leaf.text);
    assert!(
        out_leaf
            .text
            .contains("omitted dirs: crates/agyrs-search/src/scan/ (2)"),
        "expected single-branch drill-down to leaf:\n{}",
        out_leaf.text
    );
}

#[tokio::test]
async fn content_mode_truncation_reports_total_files_and_omitted_dirs_for_max_results_and_budget() {
    let ws = TempWorkspace::new("content-nf2-dist");
    for i in 0..6 {
        ws.write_file(
            &format!("crates/agy-alpha/a_{i:02}.rs"),
            &format!(
                "let a1_{i:02} = NF2_TOKEN; // padding text for budget test\nlet a2_{i:02} = NF2_TOKEN;\n"
            ),
        );
    }
    for i in 0..35 {
        ws.write_file(
            &format!("crates/agyrs-outline/o_{i:02}.rs"),
            &format!(
                "let o1_{i:02} = NF2_TOKEN; // padding text for budget test\nlet o2_{i:02} = NF2_TOKEN;\n"
            ),
        );
    }
    for i in 0..40 {
        ws.write_file(
            &format!("crates/agyrs-search/s_{i:02}.rs"),
            &format!(
                "let s1_{i:02} = NF2_TOKEN; // padding text for budget test\nlet s2_{i:02} = NF2_TOKEN;\n"
            ),
        );
    }

    let analyzer = Arc::new(NoopAstAnalyzer);
    let out_max = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "NF2_TOKEN", "max_results": 10 }
            ]
        }),
        &ws.root,
        ToolRuntimeConfig::default(),
        Arc::clone(&analyzer) as Arc<dyn AstAnalyzer>,
    )
    .await;

    assert!(!out_max.is_error, "{}", out_max.text);
    assert!(
        out_max.text.contains("[Base: \"crates/agy-alpha\"]"),
        "{}",
        out_max.text
    );
    assert!(
        out_max.text.contains(
            "[truncated at 10 matches; 81 files total (76 omitted); omitted dirs (from cwd): crates/agyrs-search/ (40), crates/agyrs-outline/ (35), crates/agy-alpha/ (1)]"
        ),
        "expected exact NF2 total files and adaptive omitted dirs across >64 files:\n{}",
        out_max.text
    );
    assert!(
        !out_max.text.contains("[incomplete scan:"),
        "max_results probe must not trigger incomplete scan banner:\n{}",
        out_max.text
    );

    // Budget-packed content truncation under tight inline_max_bytes.
    let tight_cfg = ToolRuntimeConfig {
        inline_max_bytes: 1_400,
        call_timeout_secs: 30,
        ..ToolRuntimeConfig::default()
    };
    let out_budget = run_batch_search(
        json!({
            "queries": [
                { "type": "text", "pattern": "NF2_TOKEN", "max_results": 40 }
            ]
        }),
        &ws.root,
        tight_cfg,
        analyzer,
    )
    .await;

    assert!(!out_budget.is_error, "{}", out_budget.text);
    assert!(
        out_budget.text.len() <= tight_cfg.inline_max_bytes,
        "output {}B exceeded ceiling {}B",
        out_budget.text.len(),
        tight_cfg.inline_max_bytes
    );
    assert!(out_budget.text.contains("truncated"), "{}", out_budget.text);
    assert!(
        out_budget.text.contains("of 81 files"),
        "budget-packed notice should include total matched files:\n{}",
        out_budget.text
    );
    assert!(
        out_budget.text.contains("omitted dirs:")
            && out_budget.text.contains("crates/agyrs-search/"),
        "budget-packed notice should include omitted dirs distribution:\n{}",
        out_budget.text
    );
}
